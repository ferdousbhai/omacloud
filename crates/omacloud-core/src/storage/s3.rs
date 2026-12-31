//! Direct S3 / Cloudflare R2 / Hetzner / MinIO storage backend with AWS SigV4 signing.

use std::{collections::BTreeMap, fmt::Write as _, time::Duration};

use bytes::Bytes;
use sha2::{Digest as _, Sha256};

use crate::{
    http::{
        HttpResponse, Url, parse_http_date, parse_iso8601_utc, parse_retry_after, percent_encode, percent_encode_path,
        utc_now_ymdhms,
    },
    net::storage_client,
    storage::{
        IO_TIMEOUT, ListEntry, MAX_OBJECT_BYTES, ObjectMeta, ObjectStore, SHORT_TIMEOUT, StorageError,
        StorageErrorKind, parse_retries, retry, retry_create_only,
    },
};

const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// S3-compatible object store (Cloudflare R2, AWS S3, Hetzner Object Storage, MinIO, SeaweedFS).
pub struct S3Store {
    scheme_str: String,
    host_header: String,
    base_path: String,
    bucket: String,
    region: String,
    root: String,
    access_key_id: String,
    secret_access_key: String,
    session_token: Option<String>,
    virtual_host_style: bool,
    retries: usize,
}

impl std::fmt::Debug for S3Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Store")
            .field("endpoint", &format!("{}://{}", self.scheme_str, self.host_header))
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl S3Store {
    /// Construct an S3 store from `RepoSpec::options`.
    ///
    /// # Errors
    ///
    /// If required fields (`bucket`) or `endpoint` / `retry` are invalid.
    pub fn new(options: &BTreeMap<String, String>, retries_override: Option<usize>) -> Result<Self, StorageError> {
        let bucket = options
            .get("bucket")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| StorageError::config_invalid("S3 config is missing `bucket`"))?;
        let region = options
            .get("region")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "us-east-1".to_string());
        let endpoint_raw = options
            .get("endpoint")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("https://s3.{region}.amazonaws.com"));
        let parsed = Url::parse(&endpoint_raw)
            .map_err(|e| StorageError::config_invalid(format!("invalid S3 endpoint `{endpoint_raw}`: {e}")))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(StorageError::config_invalid(format!(
                "S3 endpoint must use http:// or https://: `{endpoint_raw}`"
            )));
        }
        let virtual_host_style = options
            .get("enable_virtual_host_style")
            .is_some_and(|v| v.eq_ignore_ascii_case("true") || v == "1");
        let host_header = if virtual_host_style {
            format!("{bucket}.{}", parsed.host_header())
        } else {
            parsed.host_header()
        };
        let base_path = parsed.path().trim_matches('/').to_string();
        let root = options
            .get("root")
            .map_or("", String::as_str)
            .trim_matches('/')
            .to_string();
        let access_key_id = options.get("access_key_id").cloned().unwrap_or_default();
        let secret_access_key = options.get("secret_access_key").cloned().unwrap_or_default();
        let session_token = options.get("session_token").filter(|s| !s.is_empty()).cloned();
        let retries = match retries_override {
            Some(n) => n,
            None => parse_retries(options)?,
        };
        Ok(Self {
            scheme_str: parsed.scheme().to_string(),
            host_header,
            base_path,
            bucket,
            region,
            root,
            access_key_id,
            secret_access_key,
            session_token,
            virtual_host_style,
            retries,
        })
    }

    fn full_key(&self, rel: &str) -> String {
        let rel = rel.trim_start_matches('/');
        match (self.root.is_empty(), rel.is_empty()) {
            (true, _) => rel.to_string(),
            (false, true) => self.root.clone(),
            (false, false) => format!("{}/{rel}", self.root),
        }
    }

    fn canonical_uri(&self, full_key: &str) -> String {
        let mut parts = Vec::new();
        if !self.base_path.is_empty() {
            parts.push(percent_encode_path(&self.base_path));
        }
        if !self.virtual_host_style {
            parts.push(percent_encode(&self.bucket));
        }
        if !full_key.is_empty() {
            parts.push(percent_encode_path(full_key));
        }
        if parts.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", parts.join("/"))
        }
    }

    fn sign_and_send(
        &self,
        method: &str,
        full_key: &str,
        query: &[(&str, &str)],
        extra_headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<HttpResponse, StorageError> {
        let (y, mo, d, h, mi, s) = utc_now_ymdhms();
        let date = format!("{y:04}{mo:02}{d:02}");
        let amz_date = format!("{date}T{h:02}{mi:02}{s:02}Z");
        let payload_hash = match body {
            Some(b) if !b.is_empty() => hex::encode(Sha256::digest(b)),
            _ => EMPTY_SHA256.to_string(),
        };
        let uri = self.canonical_uri(full_key);
        let canonical_query = canonical_query_string(query);

        let auth = self.sign_headers(method, &uri, &canonical_query, &date, &amz_date, &payload_hash);
        let url = if canonical_query.is_empty() {
            format!("{}://{}{uri}", self.scheme_str, self.host_header)
        } else {
            format!("{}://{}{uri}?{canonical_query}", self.scheme_str, self.host_header)
        };

        let mut headers: Vec<(&str, &str)> = Vec::with_capacity(extra_headers.len() + 4);
        headers.push(("x-amz-date", &amz_date));
        headers.push(("x-amz-content-sha256", &payload_hash));
        if let Some(tok) = &self.session_token {
            headers.push(("x-amz-security-token", tok));
        }
        if let Some(auth_val) = &auth {
            headers.push(("authorization", auth_val));
        }
        headers.extend_from_slice(extra_headers);

        storage_client()
            .request(method, &url, &headers, body, Some(timeout), MAX_OBJECT_BYTES)
            .map_err(StorageError::from_http)
    }

    fn sign_headers(
        &self,
        method: &str,
        canonical_uri: &str,
        canonical_query: &str,
        date: &str,
        amz_date: &str,
        payload_hash: &str,
    ) -> Option<String> {
        if self.access_key_id.is_empty() && self.secret_access_key.is_empty() {
            return None;
        }
        let mut canonical_headers = format!(
            "host:{}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{amz_date}\n",
            self.host_header
        );
        let mut signed_headers = String::from("host;x-amz-content-sha256;x-amz-date");
        if let Some(tok) = &self.session_token {
            let _ = writeln!(canonical_headers, "x-amz-security-token:{tok}");
            signed_headers.push_str(";x-amz-security-token");
        }
        let canonical_request = format!(
            "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
        );
        let scope = format!("{date}/{}/s3/aws4_request", self.region);
        let sig = sigv4_signature(
            &self.secret_access_key,
            date,
            &self.region,
            amz_date,
            &scope,
            &canonical_request,
        );
        Some(format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={sig}",
            self.access_key_id
        ))
    }

    fn presign_at(&self, full_key: &str, valid: Duration, date: &str, amz_date: &str) -> String {
        let uri = self.canonical_uri(full_key);
        let scope = format!("{date}/{}/s3/aws4_request", self.region);
        let credential = format!("{}/{scope}", self.access_key_id);
        let expires = valid.as_secs().max(1).to_string();
        let mut params: Vec<(&str, &str)> = vec![
            ("X-Amz-Algorithm", "AWS4-HMAC-SHA256"),
            ("X-Amz-Credential", &credential),
            ("X-Amz-Date", amz_date),
            ("X-Amz-Expires", &expires),
            ("X-Amz-SignedHeaders", "host"),
        ];
        if let Some(tok) = &self.session_token {
            params.push(("X-Amz-Security-Token", tok));
        }
        let canonical_query = canonical_query_string(&params);
        let canonical_request = format!(
            "GET\n{uri}\n{canonical_query}\nhost:{}\n\nhost\nUNSIGNED-PAYLOAD",
            self.host_header
        );
        let sig = sigv4_signature(
            &self.secret_access_key,
            date,
            &self.region,
            amz_date,
            &scope,
            &canonical_request,
        );
        format!(
            "{}://{}{uri}?{canonical_query}&X-Amz-Signature={sig}",
            self.scheme_str, self.host_header
        )
    }
}

impl ObjectStore for S3Store {
    fn scheme(&self) -> &'static str {
        "s3"
    }

    fn location(&self) -> String {
        self.bucket.clone()
    }

    fn root(&self) -> &str {
        &self.root
    }

    fn supports_start_after(&self) -> bool {
        true
    }

    fn stat(&self, path: &str) -> Result<ObjectMeta, StorageError> {
        let key = self.full_key(path);
        retry(self.retries, || {
            let resp = self.sign_and_send("HEAD", &key, &[], &[], None, SHORT_TIMEOUT)?;
            if resp.is_success() {
                let size = resp
                    .header("content-length")
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .unwrap_or(0);
                let last_modified = resp.header("last-modified").and_then(parse_http_date);
                return Ok(ObjectMeta { size, last_modified });
            }
            Err(parse_s3_error(&resp))
        })
    }

    fn read(&self, path: &str) -> Result<Bytes, StorageError> {
        let key = self.full_key(path);
        retry(self.retries, || {
            let resp = self.sign_and_send("GET", &key, &[], &[], None, IO_TIMEOUT)?;
            if resp.is_success() {
                return Ok(Bytes::from(resp.body));
            }
            Err(parse_s3_error(&resp))
        })
    }

    fn read_range(&self, path: &str, offset: u64, length: u64) -> Result<Bytes, StorageError> {
        if length == 0 {
            return Ok(Bytes::new());
        }
        let end = offset
            .checked_add(length - 1)
            .ok_or_else(|| StorageError::new(StorageErrorKind::Unexpected, "range overflow"))?;
        let range = format!("bytes={offset}-{end}");
        let key = self.full_key(path);
        retry(self.retries, || {
            let resp = self.sign_and_send("GET", &key, &[], &[("range", &range)], None, IO_TIMEOUT)?;
            if resp.status == 206 || (resp.status == 200 && offset == 0 && resp.body.len() as u64 == length) {
                if resp.body.len() as u64 != length {
                    return Err(StorageError::new(
                        StorageErrorKind::Unexpected,
                        format!(
                            "S3 range read returned {} bytes for bytes={offset}-{end} (expected {length})",
                            resp.body.len()
                        ),
                    )
                    .temporary());
                }
                return Ok(Bytes::from(resp.body));
            }
            if resp.is_success() {
                return Err(StorageError::new(
                    StorageErrorKind::Unexpected,
                    format!("S3 range read answered {} instead of 206 Partial Content", resp.status),
                )
                .with_status(resp.status));
            }
            Err(parse_s3_error(&resp))
        })
    }

    fn write(&self, path: &str, data: Vec<u8>) -> Result<(), StorageError> {
        let key = self.full_key(path);
        retry(self.retries, || {
            let resp = self.sign_and_send("PUT", &key, &[], &[], Some(&data), IO_TIMEOUT)?;
            if resp.is_success() {
                return Ok(());
            }
            Err(parse_s3_error(&resp))
        })
    }

    fn write_if_not_exists(&self, path: &str, data: Vec<u8>) -> Result<bool, StorageError> {
        let key = self.full_key(path);
        retry_create_only(|| {
            let resp = self.sign_and_send("PUT", &key, &[], &[("if-none-match", "*")], Some(&data), SHORT_TIMEOUT)?;
            if resp.is_success() {
                return Ok(true);
            }
            let err = parse_s3_error(&resp);
            if err.kind == StorageErrorKind::AlreadyExists {
                return Ok(false);
            }
            Err(err)
        })
    }

    fn delete(&self, path: &str) -> Result<(), StorageError> {
        let key = self.full_key(path);
        retry(self.retries, || {
            let resp = self.sign_and_send("DELETE", &key, &[], &[], None, SHORT_TIMEOUT)?;
            if resp.is_success() || resp.status == 404 {
                return Ok(());
            }
            Err(parse_s3_error(&resp))
        })
    }

    fn create_dir(&self, _path: &str) -> Result<(), StorageError> {
        // S3 prefixes need no empty directory marker objects.
        Ok(())
    }

    fn list(&self, dir: &str, recursive: bool, start_after: Option<&str>) -> Result<Vec<ListEntry>, StorageError> {
        let dir_clean = dir.trim_matches('/');
        let prefix = match (self.root.is_empty(), dir_clean.is_empty()) {
            (true, true) => String::new(),
            (true, false) => format!("{dir_clean}/"),
            (false, true) => format!("{}/", self.root),
            (false, false) => format!("{}/{dir_clean}/", self.root),
        };
        let root_prefix = if self.root.is_empty() {
            String::new()
        } else {
            format!("{}/", self.root)
        };
        let full_start_after = start_after.map(|sa| self.full_key(sa));

        let mut entries = Vec::new();
        let mut token: Option<String> = None;

        loop {
            let mut params: Vec<(&str, &str)> = vec![("list-type", "2")];
            if !prefix.is_empty() {
                params.push(("prefix", &prefix));
            }
            if !recursive {
                params.push(("delimiter", "/"));
            }
            if let Some(tok) = &token {
                params.push(("continuation-token", tok));
            } else if let Some(sa) = &full_start_after {
                params.push(("start-after", sa));
            }

            let resp = retry(self.retries, || {
                let r = self.sign_and_send("GET", "", &params, &[], None, SHORT_TIMEOUT)?;
                if r.is_success() {
                    return Ok(r);
                }
                Err(parse_s3_error(&r))
            })?;

            let xml = String::from_utf8_lossy(&resp.body);
            for block in xml_blocks(&xml, "Contents") {
                let Some(full_key) = xml_tag(block, "Key") else {
                    continue;
                };
                if full_key.ends_with('/') {
                    continue;
                }
                let rel = full_key.strip_prefix(&root_prefix).unwrap_or(&full_key).to_string();
                let name = rel.rsplit('/').next().unwrap_or(&rel).to_string();
                let size = xml_tag(block, "Size").and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                let last_modified = xml_tag(block, "LastModified").and_then(|s| parse_iso8601_utc(&s));
                entries.push(ListEntry {
                    path: rel,
                    name,
                    is_dir: false,
                    size,
                    last_modified,
                });
            }
            for block in xml_blocks(&xml, "CommonPrefixes") {
                let Some(full_pref) = xml_tag(block, "Prefix") else {
                    continue;
                };
                let rel = full_pref.strip_prefix(&root_prefix).unwrap_or(&full_pref).to_string();
                let trimmed = rel.trim_end_matches('/');
                let name = trimmed.rsplit('/').next().unwrap_or(trimmed).to_string();
                entries.push(ListEntry {
                    path: rel,
                    name,
                    is_dir: true,
                    size: 0,
                    last_modified: None,
                });
            }

            let truncated = xml_tag(&xml, "IsTruncated").is_some_and(|v| v.eq_ignore_ascii_case("true"));
            let next = xml_tag(&xml, "NextContinuationToken").filter(|s| !s.is_empty());
            if truncated && let Some(next_tok) = next {
                token = Some(next_tok);
            } else {
                break;
            }
        }
        Ok(entries)
    }

    fn presign_read(&self, path: &str, valid: Duration) -> Result<String, StorageError> {
        let (y, mo, d, h, mi, s) = utc_now_ymdhms();
        let date = format!("{y:04}{mo:02}{d:02}");
        let amz_date = format!("{date}T{h:02}{mi:02}{s:02}Z");
        let key = self.full_key(path);
        Ok(self.presign_at(&key, valid, &date, &amz_date))
    }
}

// ── SigV4 & XML Helpers ─────────────────────────────────────────────────

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut padded = [0u8; 64];
    if key.len() > 64 {
        padded[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        padded[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= padded[i];
        opad[i] ^= padded[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

fn sigv4_signature(
    secret: &str,
    date: &str,
    region: &str,
    amz_date: &str,
    scope: &str,
    canonical_request: &str,
) -> String {
    let req_hash = hex::encode(Sha256::digest(canonical_request.as_bytes()));
    let string_to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{req_hash}");
    let mut k_secret = Vec::with_capacity(4 + secret.len());
    k_secret.extend_from_slice(b"AWS4");
    k_secret.extend_from_slice(secret.as_bytes());
    let k_date = hmac_sha256(&k_secret, date.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, b"s3");
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    hex::encode(hmac_sha256(&k_signing, string_to_sign.as_bytes()))
}

fn canonical_query_string(params: &[(&str, &str)]) -> String {
    let mut encoded: Vec<(String, String)> = params
        .iter()
        .map(|(k, v)| (percent_encode(k), percent_encode(v)))
        .collect();
    encoded.sort();
    encoded
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

fn parse_s3_error(resp: &HttpResponse) -> StorageError {
    let text = resp.text_lossy();
    let code = xml_tag(&text, "Code");
    let xml_msg = xml_tag(&text, "Message");
    let retry_after = parse_retry_after(&resp.headers);
    let message = match (&code, &xml_msg) {
        (Some(c), Some(m)) => format!("S3Error {{ code: {c:?}, message: {m:?} }} (status: {})", resp.status),
        (Some(c), None) => format!("S3Error {{ code: {c:?} }} (status: {})", resp.status),
        _ if !text.trim().is_empty() => format!("S3 answered {}: {}", resp.status, text.trim()),
        _ => format!("S3 answered status: {}", resp.status),
    };
    let (kind, temporary) = match resp.status {
        // the bucket itself: as "not found" it would pass for an empty one
        404 if code.as_deref() == Some("NoSuchBucket") => (StorageErrorKind::Unexpected, false),
        404 => (StorageErrorKind::NotFound, false),
        412 => (StorageErrorKind::AlreadyExists, false),
        409 => {
            if matches!(
                code.as_deref(),
                Some("ConditionalRequestConflict" | "PreconditionFailed")
            ) {
                (StorageErrorKind::AlreadyExists, false)
            } else {
                // R2 returns 409 on bucket/object lock delete refusal: do not retry.
                (StorageErrorKind::Unexpected, false)
            }
        }
        401 | 403 => (StorageErrorKind::PermissionDenied, false),
        429 => (StorageErrorKind::RateLimited, true),
        503 if code.as_deref() == Some("SlowDown") => (StorageErrorKind::RateLimited, true),
        408 | 500 | 502 | 503 | 504 => (StorageErrorKind::Unexpected, true),
        _ => (StorageErrorKind::Unexpected, false),
    };
    let mut err = StorageError::new(kind, message)
        .with_status(resp.status)
        .with_retry_after(retry_after);
    if temporary {
        err = err.temporary();
    }
    err
}

fn xml_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open_plain = format!("<{tag}>");
    let open_attr = format!("<{tag} ");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(pos) = find_open_tag(rest, &open_plain, &open_attr) {
        let after_open = &rest[pos..];
        let Some(gt) = after_open.find('>') else {
            break;
        };
        let content_start = &after_open[gt + 1..];
        let Some(end) = content_start.find(&close) else {
            break;
        };
        out.push(&content_start[..end]);
        rest = &content_start[end + close.len()..];
    }
    out
}

fn find_open_tag(haystack: &str, plain: &str, with_attr: &str) -> Option<usize> {
    match (haystack.find(plain), haystack.find(with_attr)) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn xml_tag(xml: &str, tag: &str) -> Option<String> {
    xml_blocks(xml, tag).into_iter().next().map(xml_unescape)
}

fn xml_unescape(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp + 1..];
        let Some(semi) = rest.find(';') else {
            out.push('&');
            out.push_str(rest);
            return out;
        };
        let entity = &rest[..semi];
        rest = &rest[semi + 1..];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                if let Some(ch) = u32::from_str_radix(&entity[2..], 16).ok().and_then(char::from_u32) {
                    out.push(ch);
                }
            }
            _ if entity.starts_with('#') => {
                if let Some(ch) = entity[1..].parse::<u32>().ok().and_then(char::from_u32) {
                    out.push(ch);
                }
            }
            other => {
                out.push('&');
                out.push_str(other);
                out.push(';');
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Official AWS S3 SigV4 presigned URL test vector (AWS S3 API docs).
    #[test]
    fn sigv4_presigned_url_matches_aws_reference_vector() {
        let opts: BTreeMap<String, String> = [
            ("bucket".into(), "examplebucket".into()),
            ("region".into(), "us-east-1".into()),
            ("endpoint".into(), "https://s3.amazonaws.com".into()),
            ("access_key_id".into(), "AKIAIOSFODNN7EXAMPLE".into()),
            (
                "secret_access_key".into(),
                "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            ),
            ("enable_virtual_host_style".into(), "true".into()),
        ]
        .into();
        let store = S3Store::new(&opts, Some(0)).unwrap();
        let url = store.presign_at("test.txt", Duration::from_secs(86400), "20130524", "20130524T000000Z");
        assert!(
            url.ends_with("&X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"),
            "unexpected presigned URL: {url}"
        );
    }

    #[test]
    fn a_missing_bucket_is_not_an_empty_one() {
        let answer = |code: &str| {
            parse_s3_error(&HttpResponse {
                status: 404,
                headers: Default::default(),
                body: format!("<Error><Code>{code}</Code><Message>gone</Message></Error>").into(),
            })
        };
        let gone = answer("NoSuchBucket");
        assert_eq!(gone.kind, StorageErrorKind::Unexpected);
        assert!(gone.message.contains("NoSuchBucket"), "{}", gone.message);
        assert_eq!(answer("NoSuchKey").kind, StorageErrorKind::NotFound);
    }

    #[test]
    fn xml_unescape_handles_entities_and_numeric_refs() {
        assert_eq!(
            xml_unescape("a &amp; b &lt;c&gt; &quot;d&quot; &apos;e&apos; &#65; &#x42;"),
            "a & b <c> \"d\" 'e' A B"
        );
    }
}
