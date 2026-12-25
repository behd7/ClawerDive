//! Windows DPAPI implementation of [`SecretProtector`].

use std::ffi::c_void;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

use crate::dpapi::SecretProtector;
use crate::error::WindowsError;

const DPAPI_ENTROPY: &[u8] = b"ClawerDive.DPAPI.v1";

/// RAII guard that frees a Win32 `LocalAlloc`-owned DPAPI output buffer.
struct LocalMemGuard(*mut c_void);

impl Drop for LocalMemGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            let _ = unsafe { LocalFree(Some(HLOCAL(self.0))) };
        }
    }
}

/// Windows DPAPI-backed secret protector scoped to the current user.
#[derive(Debug, Clone, Copy, Default)]
pub struct Win32DpapiProtector;

impl Win32DpapiProtector {
    /// Create a DPAPI protector using the current user's Windows profile.
    pub fn new() -> Self {
        Self
    }

    fn run_crypt(plaintext: &[u8], protect: bool) -> Result<Vec<u8>, WindowsError> {
        if plaintext.is_empty() {
            return Err(WindowsError::InvalidInput(
                "DPAPI input must not be empty".to_owned(),
            ));
        }
        let input = CRYPT_INTEGER_BLOB {
            cbData: u32::try_from(plaintext.len()).map_err(|_| {
                WindowsError::InvalidInput("DPAPI input exceeds u32 length".to_owned())
            })?,
            pbData: plaintext.as_ptr() as *mut u8,
        };
        let entropy = CRYPT_INTEGER_BLOB {
            cbData: u32::try_from(DPAPI_ENTROPY.len()).map_err(|_| {
                WindowsError::Platform("DPAPI entropy exceeds u32 length".to_owned())
            })?,
            pbData: DPAPI_ENTROPY.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB::default();
        let result = if protect {
            unsafe {
                CryptProtectData(
                    &input,
                    PCWSTR::null(),
                    Some(&entropy),
                    None,
                    None,
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            }
        } else {
            unsafe {
                CryptUnprotectData(
                    &input,
                    None,
                    Some(&entropy),
                    None,
                    None,
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            }
        };
        // Create the guard before checking the result so a partially written
        // output buffer is freed on both success and error paths.
        let _guard = LocalMemGuard(output.pbData.cast::<c_void>());
        result.map_err(|error| {
            let operation = if protect {
                "CryptProtectData"
            } else {
                "CryptUnprotectData"
            };
            WindowsError::Platform(format!("{operation} failed: {error}"))
        })?;
        if output.pbData.is_null() || output.cbData == 0 {
            return Err(WindowsError::Platform(
                "DPAPI returned an empty output buffer".to_owned(),
            ));
        }
        let length = usize::try_from(output.cbData)
            .map_err(|_| WindowsError::Platform("DPAPI output length overflow".to_owned()))?;
        let bytes = unsafe { std::slice::from_raw_parts(output.pbData, length) }.to_vec();
        Ok(bytes)
    }
}

impl SecretProtector for Win32DpapiProtector {
    fn protect(&self, plaintext: &[u8]) -> Result<Vec<u8>, WindowsError> {
        Self::run_crypt(plaintext, true)
    }

    fn unprotect(&self, ciphertext: &[u8]) -> Result<Vec<u8>, WindowsError> {
        Self::run_crypt(ciphertext, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dpapi::EncryptedSecretVault;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "dive-windows-dpapi-{label}-{}-{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn win32_dpapi_round_trip_and_tamper_detection() {
        let protector = Win32DpapiProtector::new();
        for secret in ["sk-ascii-secret-123456", "中文密钥-秘密-🔐"] {
            let ciphertext = protector
                .protect(secret.as_bytes())
                .expect("DPAPI protect should succeed");
            assert!(!ciphertext.is_empty());
            assert_ne!(ciphertext.as_slice(), secret.as_bytes());
            assert!(!String::from_utf8_lossy(&ciphertext).contains(secret));
            let plaintext = protector
                .unprotect(&ciphertext)
                .expect("DPAPI unprotect should succeed");
            assert_eq!(plaintext, secret.as_bytes());

            let mut tampered = ciphertext.clone();
            let index = tampered.len() / 2;
            tampered[index] ^= 0xFF;
            let error = protector
                .unprotect(&tampered)
                .expect_err("tampered ciphertext must fail");
            assert!(matches!(error, WindowsError::Platform(_)));
        }
    }

    #[test]
    fn win32_dpapi_rejects_empty_input() {
        let protector = Win32DpapiProtector;
        assert!(matches!(
            protector.protect(&[]).expect_err("empty protect rejected"),
            WindowsError::InvalidInput(_)
        ));
        assert!(matches!(
            protector
                .unprotect(&[])
                .expect_err("empty unprotect rejected"),
            WindowsError::InvalidInput(_)
        ));
    }

    #[test]
    fn win32_dpapi_vault_never_writes_plaintext_to_disk() {
        let dir = temp_dir("vault");
        let path = dir.join("secrets.json");
        let secret = "very-secret-plaintext-中文-987654";
        let vault = EncryptedSecretVault::new(&path, Arc::new(Win32DpapiProtector::new()));
        vault.set("api_key", secret).expect("vault set");
        let raw = fs::read_to_string(&path).expect("read vault file");
        assert!(!raw.contains(secret));
        assert!(!raw.contains("very-secret-plaintext"));
        assert!(raw.contains("\"version\":1"));
        assert_eq!(
            vault.get("api_key").expect("vault get"),
            Some(secret.to_owned())
        );
        assert_eq!(
            vault.list_keys().expect("vault keys"),
            vec!["api_key".to_owned()]
        );
        assert!(vault.remove("api_key").expect("vault remove"));
        assert_eq!(vault.get("api_key").expect("vault get removed"), None);
        let _ = fs::remove_dir_all(&dir);
    }
}
