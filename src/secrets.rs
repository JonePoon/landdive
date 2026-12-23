//! At-rest API key protection using Windows DPAPI (`CryptProtectData` / `CryptUnprotectData`).
//!
//! Protected secrets are persisted as `dpapi:<base64>` and bound to the current Windows user
//! account (`CRYPTPROTECT_UI_FORBIDDEN`, no machine-wide flag). On non-Windows platforms this
//! module safely passes values through unchanged while keeping plaintext legacy configs readable.

/// Prefix identifying an API key encrypted at rest via Windows DPAPI.
pub const DPAPI_PREFIX: &str = "dpapi:";

/// Returns `true` when `value` carries the `dpapi:` at-rest encryption prefix.
pub fn is_protected(value: &str) -> bool {
    value.trim_start().starts_with(DPAPI_PREFIX)
}

/// Encrypt a plaintext API key for on-disk storage.
///
/// Empty strings and already-protected (`dpapi:...`) values are returned unchanged.
/// On Windows, calls Win32 `CryptProtectData` scoped to the current logged-in user with
/// `CRYPTPROTECT_UI_FORBIDDEN`. On non-Windows platforms, returns `plain` unchanged.
pub fn protect_api_key(plain: &str) -> String {
    if plain.trim().is_empty() || is_protected(plain) {
        return plain.to_owned();
    }
    #[cfg(windows)]
    {
        match win_dpapi::protect(plain.as_bytes()) {
            Ok(cipher) => {
                use base64::Engine;
                let encoded = base64::engine::general_purpose::STANDARD.encode(cipher);
                format!("{DPAPI_PREFIX}{encoded}")
            }
            Err(_) => plain.to_owned(),
        }
    }
    #[cfg(not(windows))]
    {
        plain.to_owned()
    }
}

/// Decrypt an API key loaded from disk back into plaintext for in-memory use.
///
/// Plaintext legacy values without the `dpapi:` prefix are returned unchanged.
/// On Windows, decodes base64 and calls Win32 `CryptUnprotectData` with
/// `CRYPTPROTECT_UI_FORBIDDEN`. If the ciphertext is corrupted or belongs to another
/// Windows user profile and cannot be decrypted, returns an empty string so callers
/// never transmit raw ciphertext as an API token. On non-Windows platforms, passes
/// the stored string through unchanged.
pub fn unprotect_api_key(stored: &str) -> String {
    let trimmed = stored.trim();
    let Some(encoded) = trimmed.strip_prefix(DPAPI_PREFIX) else {
        return stored.to_owned();
    };
    #[cfg(windows)]
    {
        use base64::Engine;
        let Ok(cipher) = base64::engine::general_purpose::STANDARD.decode(encoded.trim()) else {
            return String::new();
        };
        let Ok(plain_bytes) = win_dpapi::unprotect(&cipher) else {
            return String::new();
        };
        match String::from_utf8(plain_bytes) {
            Ok(text) => text,
            Err(err) => {
                let mut bytes = err.into_bytes();
                bytes.fill(0);
                String::new()
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = encoded;
        stored.to_owned()
    }
}

#[cfg(windows)]
mod win_dpapi {
    use std::ptr;

    use anyhow::{Result, bail, ensure};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
        },
    };

    /// Encrypt `plaintext` for the current Windows user only (no `CRYPTPROTECT_LOCAL_MACHINE`).
    pub(super) fn protect(plaintext: &[u8]) -> Result<Vec<u8>> {
        let len = u32::try_from(plaintext.len())
            .map_err(|_| anyhow::anyhow!("DPAPI plaintext exceeds u32::MAX bytes"))?;
        let in_blob = CRYPT_INTEGER_BLOB {
            cbData: len,
            pbData: plaintext.as_ptr().cast_mut(),
        };
        let mut out_blob = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: ptr::null_mut(),
        };
        // SAFETY: `in_blob` points to valid memory for `len` bytes; `out_blob` receives a
        // Win32 LocalAlloc buffer that we immediately copy and free with `LocalFree`.
        let ok = unsafe {
            CryptProtectData(
                &in_blob,
                ptr::null(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        };
        if ok == 0 {
            if !out_blob.pbData.is_null() {
                unsafe {
                    LocalFree(out_blob.pbData.cast());
                }
            }
            bail!(
                "CryptProtectData failed: {}",
                std::io::Error::last_os_error()
            );
        }
        ensure!(
            !out_blob.pbData.is_null(),
            "CryptProtectData returned a null output buffer"
        );
        // SAFETY: `out_blob.pbData` is valid for `out_blob.cbData` bytes and freed via `LocalFree`.
        let bytes = unsafe {
            let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
            let out = slice.to_vec();
            LocalFree(out_blob.pbData.cast());
            out
        };
        Ok(bytes)
    }

    /// Decrypt DPAPI `ciphertext` back into plaintext bytes.
    pub(super) fn unprotect(ciphertext: &[u8]) -> Result<Vec<u8>> {
        let len = u32::try_from(ciphertext.len())
            .map_err(|_| anyhow::anyhow!("DPAPI ciphertext exceeds u32::MAX bytes"))?;
        let in_blob = CRYPT_INTEGER_BLOB {
            cbData: len,
            pbData: ciphertext.as_ptr().cast_mut(),
        };
        let mut out_blob = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: ptr::null_mut(),
        };
        // SAFETY: `in_blob` points to valid memory for `len` bytes; `ppszDataDescr` is null so
        // Windows does not allocate a description string. `out_blob.pbData` is zeroed before
        // freeing via `LocalFree`.
        let ok = unsafe {
            CryptUnprotectData(
                &in_blob,
                ptr::null_mut(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        };
        if ok == 0 {
            if !out_blob.pbData.is_null() {
                unsafe {
                    LocalFree(out_blob.pbData.cast());
                }
            }
            bail!(
                "CryptUnprotectData failed: {}",
                std::io::Error::last_os_error()
            );
        }
        ensure!(
            !out_blob.pbData.is_null(),
            "CryptUnprotectData returned a null output buffer"
        );
        // SAFETY: `out_blob.pbData` is valid for `out_blob.cbData` bytes; scrub before freeing.
        let bytes = unsafe {
            let slice = std::slice::from_raw_parts_mut(out_blob.pbData, out_blob.cbData as usize);
            let out = slice.to_vec();
            slice.fill(0);
            LocalFree(out_blob.pbData.cast());
            out
        };
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plaintext_passthrough_and_empty_handling() {
        assert!(!is_protected(""));
        assert!(!is_protected("sk-plain-123456"));
        assert!(is_protected("dpapi:AAAA"));
        assert!(is_protected("  dpapi:AAAA"));

        assert_eq!(protect_api_key(""), "");
        assert_eq!(protect_api_key("   "), "   ");
        assert_eq!(unprotect_api_key(""), "");
        assert_eq!(unprotect_api_key("sk-legacy-plaintext"), "sk-legacy-plaintext");
    }

    #[test]
    fn protect_and_unprotect_round_trip_and_idempotency() {
        let secret = "sk-landdive-dpapi-roundtrip-测试密钥-9876543210";
        let stored = protect_api_key(secret);

        #[cfg(windows)]
        {
            assert!(is_protected(&stored));
            assert!(!stored.contains(secret));
            // Protecting an already-protected value must be a no-op (never double-encrypt).
            assert_eq!(protect_api_key(&stored), stored);
            assert_eq!(unprotect_api_key(&stored), secret);
        }
        #[cfg(not(windows))]
        {
            assert_eq!(stored, secret);
            assert_eq!(unprotect_api_key(&stored), secret);
        }
    }

    #[cfg(windows)]
    #[test]
    fn corrupted_dpapi_payload_degrades_safely_to_empty_string() {
        assert_eq!(unprotect_api_key("dpapi:not!!valid!!base64"), "");
        assert_eq!(unprotect_api_key("dpapi:AQIDBAUG"), "");
    }
}
