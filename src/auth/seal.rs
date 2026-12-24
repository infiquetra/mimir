//! Encryption at rest for the fallback sign-in file.
//!
//! Windows has no owner-only file mode, so the file is encrypted with the
//! current user's own key (DPAPI). Another account, or a copy of the file on
//! another computer, cannot read it. Unix relies on the `0600` file mode and
//! both functions return the text unchanged.

use std::io;

#[cfg(not(windows))]
pub(super) fn close(text: String) -> io::Result<String> {
    Ok(text)
}

#[cfg(not(windows))]
pub(super) fn open(text: String) -> String {
    text
}

#[cfg(windows)]
const PREFIX: &str = "vardis-dpapi-1:";

/// Encrypt, or fail. Tokens are never written in the clear instead.
#[cfg(windows)]
pub(super) fn close(text: String) -> io::Result<String> {
    use base64::Engine;
    let sealed = dpapi(text.as_bytes(), true)?;
    tracing::debug!("[AUTH] sign-in file encrypted for the current Windows user");
    let body = base64::engine::general_purpose::STANDARD.encode(sealed);
    Ok(format!("{PREFIX}{body}"))
}

/// Text that cannot be decrypted is returned as it is. It is not JSON, so the
/// caller treats it like any other damaged file.
#[cfg(windows)]
pub(super) fn open(text: String) -> String {
    use base64::Engine;
    let Some(body) = text.trim().strip_prefix(PREFIX) else {
        return text;
    };
    let opened = base64::engine::general_purpose::STANDARD
        .decode(body)
        .map_err(io::Error::other)
        .and_then(|sealed| dpapi(&sealed, false))
        .and_then(|bytes| String::from_utf8(bytes).map_err(io::Error::other));
    match opened {
        Ok(opened) => opened,
        Err(_) => {
            tracing::warn!("[AUTH] the sign-in file belongs to another Windows user or is damaged");
            text
        }
    }
}

#[cfg(windows)]
fn dpapi(input: &[u8], seal: bool) -> io::Result<Vec<u8>> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    let source = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(input.len()).map_err(io::Error::other)?,
        pbData: input.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };
    let flags = CRYPTPROTECT_UI_FORBIDDEN;
    // SAFETY: `source` covers `input`, which outlives the call and is only
    // read. The optional arguments are null. `output` is a valid place for the
    // buffer that Windows allocates on success.
    let done = unsafe {
        if seal {
            CryptProtectData(&source, null(), null(), null(), null(), flags, &mut output)
        } else {
            CryptUnprotectData(
                &source,
                null_mut(),
                null(),
                null(),
                null(),
                flags,
                &mut output,
            )
        }
    };
    if done == 0 || output.pbData.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: on success `output` describes one buffer of `cbData` bytes that
    // this code owns. It is copied, cleared and freed exactly once.
    unsafe {
        let buffer = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let copy = buffer.to_vec();
        buffer.fill(0);
        LocalFree(output.pbData.cast());
        Ok(copy)
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn sealed_text_hides_its_content_and_opens_again() {
        let text = "{\"refresh\":\"secret-refresh-value\"}".to_string();
        let sealed = close(text.clone()).unwrap();
        assert!(sealed.starts_with(PREFIX) && !sealed.contains("secret"));
        assert_eq!(open(sealed), text);
    }

    #[test]
    fn damaged_or_plain_text_is_left_alone() {
        for text in [
            "{}",
            "vardis-dpapi-1:",
            "vardis-dpapi-1:not base64",
            "vardis-dpapi-1:AAAA",
        ] {
            assert_eq!(open(text.to_string()), text);
        }
    }
}
