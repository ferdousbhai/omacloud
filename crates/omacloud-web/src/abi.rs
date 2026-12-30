//! What the page calls, with no generated glue: it copies bytes into memory
//! from `alloc`, calls, and reads the answer: a length (4 bytes, little
//! endian), a status byte (0 done, 1 failed) and the content or the error's
//! words. The page frees both with `dealloc`.

use std::alloc::{Layout, alloc as raw_alloc, dealloc as raw_dealloc};
use std::cell::RefCell;

use crate::{Reader, Result};

thread_local! {
    static READER: RefCell<Option<Reader>> = const { RefCell::new(None) };
}

fn layout(len: usize) -> Layout {
    Layout::from_size_align(len.max(1), 1).expect("allocation too large")
}

#[unsafe(no_mangle)]
pub extern "C" fn alloc(len: usize) -> *mut u8 {
    // SAFETY: layout has non-zero size and alignment 1
    let ptr = unsafe { raw_alloc(layout(len)) };
    assert!(!ptr.is_null(), "out of memory");
    ptr
}

/// # Safety
///
/// `ptr` and `len` are an `alloc` of that length, or an answer and its whole
/// length (content plus 5).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dealloc(ptr: *mut u8, len: usize) {
    if !ptr.is_null() {
        // SAFETY: matches the layout used in `alloc`
        unsafe { raw_dealloc(ptr, layout(len)) };
    }
}

fn answer(result: Result<Vec<u8>>) -> *mut u8 {
    let (status, content) = match result {
        Ok(content) => (0, content),
        Err(e) => (1, e.into_bytes()),
    };
    let (status, content) = match u32::try_from(content.len())
        .ok()
        .and_then(|_| content.len().checked_add(5))
    {
        Some(_) => (status, content),
        None => (1, b"response too large".to_vec()),
    };
    let ptr = alloc(content.len() + 5);
    let len = u32::try_from(content.len()).expect("checked above").to_le_bytes();
    // within the allocation just made
    unsafe {
        ptr.copy_from_nonoverlapping(len.as_ptr(), 4);
        ptr.add(4).write(status);
        ptr.add(5).copy_from_nonoverlapping(content.as_ptr(), content.len());
    }
    ptr
}

/// The page's bytes; it keeps them alive for the call.
unsafe fn bytes<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    unsafe { std::slice::from_raw_parts(ptr, len) }
}

unsafe fn text<'a>(ptr: *const u8, len: usize) -> Result<&'a str> {
    std::str::from_utf8(unsafe { bytes(ptr, len) }).map_err(|_| "not text".to_string())
}

fn with<T>(f: impl FnOnce(&mut Reader) -> Result<T>) -> Result<T> {
    READER.with_borrow_mut(|r| f(r.as_mut().ok_or("the repository isn't open")?))
}

/// # Safety
///
/// Each pointer and length is memory the page filled.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn open(password: *const u8, password_len: usize, key: *const u8, key_len: usize) -> *mut u8 {
    answer((|| {
        let reader = Reader::open(unsafe { text(password, password_len) }?, unsafe { bytes(key, key_len) })?;
        READER.set(Some(reader));
        Ok(Vec::new())
    })())
}

/// Open with the repository's master key itself (JSON, as a web code
/// carries it): no password to work out.
///
/// # Safety
///
/// As [`open`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn open_key(master: *const u8, len: usize) -> *mut u8 {
    answer((|| {
        READER.set(Some(Reader::with_key(unsafe { bytes(master, len) })?));
        Ok(Vec::new())
    })())
}

/// 64-hex SHA-256 fingerprint of the opened repository's master key.
#[unsafe(no_mangle)]
pub extern "C" fn key_fingerprint() -> *mut u8 {
    answer(with(|r| Ok(r.key_fingerprint().into_bytes())))
}

/// # Safety
///
/// As [`open`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn file(stored: *const u8, len: usize) -> *mut u8 {
    answer(with(|r| r.file(unsafe { bytes(stored, len) })))
}

/// # Safety
///
/// As [`open`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn add_index(stored: *const u8, len: usize) -> *mut u8 {
    answer(with(|r| {
        Ok(r.add_index(unsafe { bytes(stored, len) })?.to_string().into_bytes())
    }))
}

/// # Safety
///
/// As [`open`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn locate(blob: *const u8, len: usize) -> *mut u8 {
    answer(with(|r| {
        let at = r.locate(unsafe { text(blob, len) }?).ok_or("not in the index")?;
        serde_json::to_vec(&at).map_err(|e| e.to_string())
    }))
}

/// # Safety
///
/// As [`open`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn blob(blob: *const u8, len: usize, stored: *const u8, stored_len: usize) -> *mut u8 {
    answer(with(|r| {
        r.blob(unsafe { text(blob, len) }?, unsafe { bytes(stored, stored_len) })
    }))
}

/// Open what a web link's computer left for it; needs no open repository.
///
/// # Safety
///
/// As [`open`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn unseal(seed: *const u8, seed_len: usize, sealed: *const u8, sealed_len: usize) -> *mut u8 {
    answer(crate::link::unseal(unsafe { bytes(seed, seed_len) }, unsafe {
        bytes(sealed, sealed_len)
    }))
}

/// A file for the account's inbox (see [`crate::upload::make`]); `mtime` is
/// its number as text.
///
/// # Safety
///
/// As [`open`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn upload(
    seed: *const u8,
    seed_len: usize,
    endorsement: *const u8,
    endorsement_len: usize,
    path: *const u8,
    path_len: usize,
    mtime: *const u8,
    mtime_len: usize,
    nonce: *const u8,
    nonce_len: usize,
    content: *const u8,
    content_len: usize,
) -> *mut u8 {
    answer(with(|r| {
        let nonce: [u8; 16] = unsafe { bytes(nonce, nonce_len) }
            .try_into()
            .map_err(|_| "a nonce is 16 bytes".to_string())?;
        let mtime = unsafe { text(mtime, mtime_len) }?
            .parse()
            .map_err(|_| "mtime must be a number".to_string())?;
        crate::upload::make(
            r,
            unsafe { bytes(seed, seed_len) },
            unsafe { text(endorsement, endorsement_len) }?,
            unsafe { text(path, path_len) }?,
            mtime,
            nonce,
            unsafe { bytes(content, content_len) },
        )
    }))
}

/// A signed inbox action (`delete`, `rename`, or `mkdir`) sealed with the repository key.
///
/// # Safety
///
/// As [`open`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn action(
    seed: *const u8,
    seed_len: usize,
    endorsement: *const u8,
    endorsement_len: usize,
    op: *const u8,
    op_len: usize,
    path: *const u8,
    path_len: usize,
    to: *const u8,
    to_len: usize,
    nonce: *const u8,
    nonce_len: usize,
) -> *mut u8 {
    answer(with(|r| {
        let nonce: [u8; 16] = unsafe { bytes(nonce, nonce_len) }
            .try_into()
            .map_err(|_| "a nonce is 16 bytes".to_string())?;
        crate::upload::make_action(
            r,
            unsafe { bytes(seed, seed_len) },
            unsafe { text(endorsement, endorsement_len) }?,
            unsafe { text(op, op_len) }?,
            unsafe { text(path, path_len) }?,
            unsafe { text(to, to_len) }?,
            nonce,
        )
    }))
}

/// Derive the 64-char hex account root public key from a 28-char recovery code.
///
/// # Safety
///
/// As [`open`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn recovery_root(code: *const u8, code_len: usize) -> *mut u8 {
    answer((|| {
        let hex = crate::recovery::root_hex(unsafe { text(code, code_len) }?)?;
        Ok(hex.into_bytes())
    })())
}

/// Unseal a hex-encoded `crypto_box` sealed box addressed to the recovery code's root key.
///
/// # Safety
///
/// As [`open`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn recovery_open(
    code: *const u8,
    code_len: usize,
    sealed: *const u8,
    sealed_len: usize,
) -> *mut u8 {
    answer((|| {
        crate::recovery::open(unsafe { text(code, code_len) }?, unsafe { text(sealed, sealed_len) }?)
    })())
}
