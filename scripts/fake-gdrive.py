#!/usr/bin/env python3
"""The part of Google Drive API v3 and Google OAuth2 Omacloud uses, in memory,
for scripts/gdrive-sync.sh.

Supports:
- OAuth2 loopback authorization (/oauth2/auth -> 302 with code & state),
  PKCE S256 token exchange and refresh (/oauth2/token), and grant-wide
  revocation (/oauth2/revoke, invalidating all earlier tokens as Google does).
- Drive v3 files.generateIds, files.create (metadata, uploadType=multipart,
  uploadType=resumable) with atomic 409 Conflict on duplicate file IDs,
  files.list (parents OR-clauses, name, mimeType, trashed, orderBy, paging),
  files.get (metadata + appProperties, and alt=media with Range),
  files.update (uploadType=media), and files.delete.
- A flags file: a line `flaky` answers one read/list in 15 with Google Drive's
  403 userRateLimitExceeded or 503, to prove retries don't look like key_refused.
- With FAKE_GDRIVE_CORS set to a page's origin, answers (and preflights) allow
  it to read them, as Google's APIs do for a browser (scripts/web-files.sh).

    fake-gdrive.py <port file> <flags file> <client id> <client secret> [initial refresh token]
"""

import base64
import datetime
import hashlib
import json
import os
import re
import sys
import threading
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlencode, urlsplit

LOCK = threading.Lock()
FLAGS_FILE = ""
CLIENT_ID = ""
CLIENT_SECRET = ""
GENERATION = [1]
REFRESH_TOKENS: dict[str, int] = {}
ACCESS_TOKENS: dict[str, int] = {}
AUTH_CODES: dict[str, tuple[str, str]] = {}
FILES: dict[str, dict] = {}
BY_PARENT: dict[str, set[str]] = {}
USED_IDS: set[str] = set()
UPLOADS: dict[str, dict] = {}
READS = [0]
SEQ = [0]
CORS = os.environ.get("FAKE_GDRIVE_CORS", "")

FOLDER_MIME = "application/vnd.google-apps.folder"
RE_PARENTS = re.compile(r"'((?:\\.|[^'\\])*)'\s+in\s+parents")
RE_NAME = re.compile(r"name\s*=\s*'((?:\\.|[^'\\])*)'")
RE_MIME_EQ = re.compile(r"mimeType\s*=\s*'((?:\\.|[^'\\])*)'")
RE_MIME_NE = re.compile(r"mimeType\s*!=\s*'((?:\\.|[^'\\])*)'")
RE_BOUNDARY = re.compile(r'boundary=("?)([^";\s]+)\1')
RE_RANGE = re.compile(r"bytes=(\d+)-(\d*)")


def now_rfc3339() -> str:
    SEQ[0] += 1
    dt = datetime.datetime.now(datetime.timezone.utc)
    return dt.strftime("%Y-%m-%dT%H:%M:%S.") + f"{(SEQ[0] % 1000):03d}Z"


def flags() -> set[str]:
    try:
        with open(FLAGS_FILE) as f:
            return set(f.read().split())
    except FileNotFoundError:
        return set()


def unescape_q(s: str) -> str:
    return s.replace("\\'", "'").replace("\\\\", "\\")


def parse_query(q: str):
    if not q:
        return False, None, None, None, None
    not_trashed = "trashed = false" in q
    m_parents = RE_PARENTS.findall(q)
    parents = {unescape_q(p) for p in m_parents} if m_parents else None
    m_name = RE_NAME.search(q)
    name = unescape_q(m_name.group(1)) if m_name else None
    m_mime_eq = RE_MIME_EQ.search(q)
    mime_eq = unescape_q(m_mime_eq.group(1)) if m_mime_eq else None
    m_mime_ne = RE_MIME_NE.search(q)
    mime_ne = unescape_q(m_mime_ne.group(1)) if m_mime_ne else None
    return not_trashed, parents, name, mime_eq, mime_ne


def query_files(q: str) -> list[dict]:
    not_trashed, parents, name, mime_eq, mime_ne = parse_query(q)
    if parents is not None:
        candidate_ids: set[str] = set()
        for p in parents:
            candidate_ids.update(BY_PARENT.get(p, ()))
        candidates = (FILES[fid] for fid in candidate_ids if fid in FILES)
    else:
        candidates = FILES.values()
    out = []
    for item in candidates:
        if not_trashed and item.get("trashed"):
            continue
        if name is not None and item.get("name") != name:
            continue
        if mime_eq is not None and item.get("mimeType") != mime_eq:
            continue
        if mime_ne is not None and item.get("mimeType") == mime_ne:
            continue
        out.append(file_meta(item))
    return out


def file_meta(item: dict) -> dict:
    out = {
        "id": item["id"],
        "name": item["name"],
        "mimeType": item["mimeType"],
        "parents": item["parents"],
        "createdTime": item["createdTime"],
        "modifiedTime": item["modifiedTime"],
        "trashed": item["trashed"],
    }
    if item["mimeType"] != FOLDER_MIME:
        out["size"] = str(len(item["data"]))
    if item.get("appProperties"):
        out["appProperties"] = item["appProperties"]
    return out


def parse_multipart(content_type: str, raw: bytes) -> tuple[dict, bytes]:
    m = RE_BOUNDARY.search(content_type)
    if not m:
        raise ValueError("missing multipart boundary")
    boundary = m.group(2).encode()
    delim = b"--" + boundary
    parts = raw.split(delim)
    # parts[0] is preamble, parts[1] is metadata, parts[2] is media, parts[-1] starts with --
    if len(parts) < 4:
        raise ValueError("expected two multipart sections")
    meta_part = parts[1].split(b"\r\n\r\n", 1)[1].removesuffix(b"\r\n")
    media_part = parts[2].split(b"\r\n\r\n", 1)[1].removesuffix(b"\r\n")
    return json.loads(meta_part.decode("utf-8")), media_part


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    disable_nagle_algorithm = True

    def log_message(self, *_):
        pass

    def answer(self, status, body=b"", headers=None):
        self.send_response(status)
        for k, v in (headers or {}).items():
            self.send_header(k, v)
        if CORS:
            self.send_header("Access-Control-Allow-Origin", CORS)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def do_OPTIONS(self):
        headers = {"Access-Control-Allow-Headers": "authorization, range", "Access-Control-Allow-Methods": "GET, POST"}
        self.answer(204 if CORS else 403, headers=headers if CORS else None)

    def answer_json(self, status, obj, headers=None):
        hdrs = {"Content-Type": "application/json"}
        if headers:
            hdrs.update(headers)
        self.answer(status, json.dumps(obj).encode("utf-8"), hdrs)

    def read_body(self) -> bytes:
        return self.rfile.read(int(self.headers.get("Content-Length", 0)))

    def check_auth(self, may_flake=False) -> bool:
        auth = self.headers.get("Authorization", "")
        if not auth.startswith("Bearer "):
            self.answer_json(401, {"error": {"code": 401, "message": "missing bearer token"}})
            return False
        tok = auth[7:]
        with LOCK:
            gen = ACCESS_TOKENS.get(tok)
            valid = gen is not None and gen >= GENERATION[0]
        if not valid:
            self.answer_json(401, {"error": {"code": 401, "message": "Invalid Credentials"}})
            return False
        if may_flake and "flaky" in flags():
            with LOCK:
                READS[0] += 1
                n = READS[0]
            if n % 15 == 0:
                self.answer_json(
                    403,
                    {"error": {"code": 403, "errors": [{"reason": "userRateLimitExceeded"}]}},
                    {"Retry-After": "0"},
                )
                return False
            if n % 15 == 7:
                self.answer_json(503, {"error": {"code": 503, "message": "Backend Error"}}, {"Retry-After": "0"})
                return False
        return True

    def create_item(self, meta: dict, data: bytes) -> None:
        with LOCK:
            file_id = meta.get("id") or f"gd_{uuid.uuid4().hex}"
            if file_id in FILES or (meta.get("id") and file_id in USED_IDS):
                self.answer_json(
                    409,
                    {"error": {"code": 409, "message": "A file already exists with the provided ID."}},
                )
                return
            USED_IDS.add(file_id)
            ts = now_rfc3339()
            item = {
                "id": file_id,
                "name": meta.get("name", ""),
                "mimeType": meta.get("mimeType", "application/octet-stream"),
                "parents": meta.get("parents", ["root"]),
                "appProperties": dict(meta.get("appProperties") or {}),
                "createdTime": ts,
                "modifiedTime": ts,
                "trashed": False,
                "data": data,
            }
            FILES[file_id] = item
            for p in item["parents"]:
                BY_PARENT.setdefault(p, set()).add(file_id)
        self.answer_json(200, file_meta(item))

    def do_GET(self):
        url = urlsplit(self.path)
        query = parse_qs(url.query, keep_blank_values=True)
        one = lambda k: query.get(k, [""])[0]

        if url.path == "/oauth2/auth":
            if one("client_id") != CLIENT_ID or one("scope") != "https://www.googleapis.com/auth/drive.file":
                return self.answer(400, b"bad oauth request")
            code = f"code-{uuid.uuid4().hex}"
            with LOCK:
                AUTH_CODES[code] = (one("redirect_uri"), one("code_challenge"))
            sep = "&" if "?" in one("redirect_uri") else "?"
            dest = one("redirect_uri") + sep + urlencode({"code": code, "state": one("state")})
            return self.answer(302, b"", {"Location": dest})

        if url.path == "/drive/v3/files/generateIds":
            if not self.check_auth(may_flake=True):
                return
            count = max(1, min(1000, int(one("count") or "10")))
            ids = [f"gen_{uuid.uuid4().hex}" for _ in range(count)]
            return self.answer_json(200, {"kind": "drive#generatedIds", "space": "drive", "ids": ids})

        if url.path == "/drive/v3/files":
            if not self.check_auth(may_flake=True):
                return
            q = one("q")
            page_size = max(1, min(1000, int(one("pageSize") or "100")))
            offset = int(one("pageToken") or "0")
            with LOCK:
                matched = query_files(q)
            if "createdTime" in one("orderBy"):
                matched.sort(key=lambda it: (it["createdTime"], it["id"]))
            else:
                matched.sort(key=lambda it: it["id"])
            page = matched[offset : offset + page_size]
            body: dict = {"files": page}
            if offset + page_size < len(matched):
                body["nextPageToken"] = str(offset + page_size)
            return self.answer_json(200, body)

        if url.path.startswith("/drive/v3/files/"):
            if not self.check_auth(may_flake=True):
                return
            file_id = url.path.removeprefix("/drive/v3/files/")
            with LOCK:
                item = FILES.get(file_id)
                data = item["data"] if item else None
                meta = file_meta(item) if item else None
            if item is None:
                return self.answer_json(404, {"error": {"code": 404, "message": "File not found"}})
            if one("alt") == "media":
                wanted = RE_RANGE.fullmatch(self.headers.get("Range", ""))
                if wanted:
                    start = int(wanted.group(1))
                    end = int(wanted.group(2)) if wanted.group(2) else len(data) - 1
                    end = min(end, len(data) - 1)
                    hdrs = {"Content-Range": f"bytes {start}-{end}/{len(data)}", "Accept-Ranges": "bytes"}
                    return self.answer(206, data[start : end + 1], hdrs)
                return self.answer(200, data, {"Accept-Ranges": "bytes"})
            return self.answer_json(200, meta)

        self.answer_json(404, {"error": {"code": 404, "message": f"unknown path {url.path}"}})

    def do_POST(self):
        url = urlsplit(self.path)
        query = parse_qs(url.query, keep_blank_values=True)
        one = lambda k: query.get(k, [""])[0]
        raw = self.read_body()

        if url.path == "/oauth2/token":
            form = {k: v[0] for k, v in parse_qs(raw.decode("utf-8"), keep_blank_values=True).items()}
            if form.get("client_id") != CLIENT_ID or (CLIENT_SECRET and form.get("client_secret") != CLIENT_SECRET):
                return self.answer_json(400, {"error": "invalid_client"})
            grant = form.get("grant_type")
            if grant == "authorization_code":
                code = form.get("code", "")
                with LOCK:
                    entry = AUTH_CODES.pop(code, None)
                if not entry:
                    return self.answer_json(400, {"error": "invalid_grant"})
                redirect_uri, challenge = entry
                if form.get("redirect_uri") != redirect_uri:
                    return self.answer_json(400, {"error": "invalid_grant"})
                verifier = form.get("code_verifier", "").encode("ascii")
                got = base64.urlsafe_b64encode(hashlib.sha256(verifier).digest()).rstrip(b"=").decode("ascii")
                if got != challenge:
                    return self.answer_json(400, {"error": "invalid_grant"})
                with LOCK:
                    gen = GENERATION[0]
                    refresh = f"rt-{gen}-{uuid.uuid4().hex}"
                    access = f"at-{gen}-{uuid.uuid4().hex}"
                    REFRESH_TOKENS[refresh] = gen
                    ACCESS_TOKENS[access] = gen
                return self.answer_json(
                    200, {"access_token": access, "refresh_token": refresh, "expires_in": 3600, "token_type": "Bearer"}
                )
            if grant == "refresh_token":
                refresh = form.get("refresh_token", "")
                with LOCK:
                    gen = REFRESH_TOKENS.get(refresh)
                    if gen is None or gen < GENERATION[0]:
                        return self.answer_json(400, {"error": "invalid_grant"})
                    access = f"at-{gen}-{uuid.uuid4().hex}"
                    ACCESS_TOKENS[access] = gen
                return self.answer_json(200, {"access_token": access, "expires_in": 3600, "token_type": "Bearer"})
            return self.answer_json(400, {"error": "unsupported_grant_type"})

        if url.path == "/oauth2/revoke":
            form = {k: v[0] for k, v in parse_qs(raw.decode("utf-8"), keep_blank_values=True).items()}
            tok = form.get("token", "")
            with LOCK:
                gen = REFRESH_TOKENS.get(tok) or ACCESS_TOKENS.get(tok)
                if gen is None or gen < GENERATION[0]:
                    return self.answer_json(400, {"error": "invalid_token"})
                # Google revokes the entire grant for (user, client_id), invalidating all earlier tokens.
                GENERATION[0] += 1
            return self.answer_json(200, {})

        if url.path == "/drive/v3/files":
            if not self.check_auth():
                return
            meta = json.loads(raw.decode("utf-8"))
            return self.create_item(meta, b"")

        if url.path == "/upload/drive/v3/files":
            if not self.check_auth():
                return
            utype = one("uploadType")
            if utype == "multipart":
                meta, data = parse_multipart(self.headers.get("Content-Type", ""), raw)
                return self.create_item(meta, data)
            if utype == "resumable":
                meta = json.loads(raw.decode("utf-8"))
                sid = uuid.uuid4().hex
                with LOCK:
                    UPLOADS[sid] = meta
                host = self.headers.get("Host", f"127.0.0.1:{self.server.server_address[1]}")
                return self.answer(200, b"", {"Location": f"http://{host}/upload/session/{sid}"})
            return self.answer_json(400, {"error": {"code": 400, "message": f"unsupported uploadType {utype}"}})

        self.answer_json(404, {"error": {"code": 404, "message": f"unknown POST {url.path}"}})

    def do_PUT(self):
        url = urlsplit(self.path)
        raw = self.read_body()
        if url.path.startswith("/upload/session/"):
            if not self.check_auth():
                return
            sid = url.path.removeprefix("/upload/session/")
            with LOCK:
                meta = UPLOADS.pop(sid, None)
            if meta is None:
                return self.answer_json(404, {"error": {"code": 404, "message": "upload session expired"}})
            return self.create_item(meta, raw)
        self.answer_json(404, {"error": {"code": 404, "message": f"unknown PUT {url.path}"}})

    def do_PATCH(self):
        url = urlsplit(self.path)
        raw = self.read_body()
        if url.path.startswith("/upload/drive/v3/files/"):
            if not self.check_auth():
                return
            file_id = url.path.removeprefix("/upload/drive/v3/files/")
            with LOCK:
                item = FILES.get(file_id)
                if item is None:
                    return self.answer_json(404, {"error": {"code": 404, "message": "File not found"}})
                item["data"] = raw
                item["modifiedTime"] = now_rfc3339()
                meta = file_meta(item)
            return self.answer_json(200, meta)
        self.answer_json(404, {"error": {"code": 404, "message": f"unknown PATCH {url.path}"}})

    def do_DELETE(self):
        url = urlsplit(self.path)
        if url.path.startswith("/drive/v3/files/"):
            if not self.check_auth():
                return
            file_id = url.path.removeprefix("/drive/v3/files/")
            with LOCK:
                old = FILES.pop(file_id, None)
                existed = old is not None
                if old is not None:
                    for p in old.get("parents", []):
                        s = BY_PARENT.get(p)
                        if s is not None:
                            s.discard(file_id)
            return self.answer(204 if existed else 404)
        self.answer_json(404, {"error": {"code": 404, "message": f"unknown DELETE {url.path}"}})


def main():
    global FLAGS_FILE, CLIENT_ID, CLIENT_SECRET
    port_file, FLAGS_FILE, CLIENT_ID, CLIENT_SECRET, *rest = sys.argv[1:]
    if rest:
        REFRESH_TOKENS[rest[0]] = GENERATION[0]
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    with open(port_file, "w") as f:
        f.write(str(server.server_address[1]))
    server.serve_forever()


if __name__ == "__main__":
    main()
