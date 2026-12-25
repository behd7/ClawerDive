//! Platform-independent encrypted secret vault backed by a [`SecretProtector`].
//!
//! Secrets are stored as base64-encoded ciphertext in a versioned JSON file.
//! The vault never caches plaintext and never prints secret material through
//! `Debug` or error messages.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde::{Deserialize, Serialize};

use crate::error::WindowsError;

const VAULT_VERSION: u32 = 1;
const MAX_TEMP_ATTEMPTS: u32 = 16;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Object-safe encryption boundary used by [`EncryptedSecretVault`].
pub trait SecretProtector: Send + Sync {
    /// Encrypt `plaintext` into an opaque ciphertext blob.
    fn protect(&self, plaintext: &[u8]) -> Result<Vec<u8>, WindowsError>;

    /// Decrypt a ciphertext blob produced by [`SecretProtector::protect`].
    fn unprotect(&self, ciphertext: &[u8]) -> Result<Vec<u8>, WindowsError>;
}

#[derive(Debug, Serialize, Deserialize)]
struct VaultFile {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    entries: BTreeMap<String, String>,
}

fn default_version() -> u32 {
    VAULT_VERSION
}

impl VaultFile {
    fn empty() -> Self {
        Self {
            version: VAULT_VERSION,
            entries: BTreeMap::new(),
        }
    }
}

/// Encrypted secret storage persisted as JSON.
pub struct EncryptedSecretVault {
    path: PathBuf,
    protector: Arc<dyn SecretProtector>,
}

impl fmt::Debug for EncryptedSecretVault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never surface entries, plaintext, ciphertext, or protector state.
        f.debug_struct("EncryptedSecretVault")
            .field("path", &self.path)
            .field("protector_present", &true)
            .finish()
    }
}

impl EncryptedSecretVault {
    /// Create a vault bound to `path` and the supplied protection backend.
    pub fn new(path: impl Into<PathBuf>, protector: Arc<dyn SecretProtector>) -> Self {
        Self {
            path: path.into(),
            protector,
        }
    }

    /// Default vault path: `%APPDATA%\ClawerDive\secrets.json`.
    pub fn default_vault_path() -> Option<PathBuf> {
        let appdata = std::env::var_os("APPDATA")?;
        if appdata.is_empty() {
            return None;
        }
        Some(
            PathBuf::from(appdata)
                .join("ClawerDive")
                .join("secrets.json"),
        )
    }

    /// Retrieve and decrypt a secret by name.
    pub fn get(&self, name: &str) -> Result<Option<String>, WindowsError> {
        validate_name(name)?;
        let vault = self.read_vault()?;
        let Some(encoded) = vault.entries.get(name) else {
            return Ok(None);
        };
        let ciphertext = STANDARD.decode(encoded).map_err(|_| {
            WindowsError::Platform("failed to decode secret vault entry".to_owned())
        })?;
        let plaintext = self.protector.unprotect(&ciphertext)?;
        let secret = String::from_utf8(plaintext).map_err(|_| {
            WindowsError::Platform("decrypted secret vault entry is not valid UTF-8".to_owned())
        })?;
        Ok(Some(secret))
    }

    /// Encrypt and store a secret, creating parent directories as needed.
    pub fn set(&self, name: &str, secret: &str) -> Result<(), WindowsError> {
        validate_name(name)?;
        if secret.trim().is_empty() {
            return Err(WindowsError::InvalidInput(
                "secret value must not be empty".to_owned(),
            ));
        }
        let ciphertext = self.protector.protect(secret.as_bytes())?;
        let encoded = STANDARD.encode(ciphertext);
        let mut vault = self.read_vault()?;
        vault.entries.insert(name.to_owned(), encoded);
        self.write_vault(&vault)
    }

    /// Remove a secret. Returns `true` when an entry was actually deleted.
    pub fn remove(&self, name: &str) -> Result<bool, WindowsError> {
        validate_name(name)?;
        let mut vault = self.read_vault()?;
        if vault.entries.remove(name).is_none() {
            return Ok(false);
        }
        self.write_vault(&vault)?;
        Ok(true)
    }

    /// List sorted secret entry names without decrypting values.
    pub fn list_keys(&self) -> Result<Vec<String>, WindowsError> {
        let vault = self.read_vault()?;
        Ok(vault.entries.into_keys().collect())
    }

    fn read_vault(&self) -> Result<VaultFile, WindowsError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(VaultFile::empty())
            }
            Err(error) => {
                return Err(WindowsError::Platform(format!(
                    "failed to read secret vault {}: {error}",
                    self.path.display()
                )))
            }
        };
        let vault: VaultFile = serde_json::from_slice(&bytes).map_err(|error| {
            WindowsError::Platform(format!(
                "failed to parse secret vault {}: {error}",
                self.path.display()
            ))
        })?;
        if vault.version != VAULT_VERSION {
            return Err(WindowsError::Platform(format!(
                "unsupported secret vault version {} in {}",
                vault.version,
                self.path.display()
            )));
        }
        Ok(vault)
    }

    fn write_vault(&self, vault: &VaultFile) -> Result<(), WindowsError> {
        let bytes = serde_json::to_vec(vault).map_err(|error| {
            WindowsError::Platform(format!("failed to serialize secret vault: {error}"))
        })?;
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|error| {
                WindowsError::Platform(format!(
                    "failed to create secret vault directory {}: {error}",
                    parent.display()
                ))
            })?;
        }
        let file_name = self.path.file_name().ok_or_else(|| {
            WindowsError::InvalidInput("secret vault path has no file name".to_owned())
        })?;
        let file_name = file_name.to_string_lossy();
        let mut temp_path = None;
        let mut temp_file = None;
        for _ in 0..MAX_TEMP_ATTEMPTS {
            let serial = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!(
                ".{file_name}.{}.{}.tmp",
                std::process::id(),
                serial
            ));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(file) => {
                    temp_path = Some(candidate);
                    temp_file = Some(file);
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(WindowsError::Platform(format!(
                        "failed to create temporary secret vault file: {error}"
                    )))
                }
            }
        }
        let Some(temp_path) = temp_path else {
            return Err(WindowsError::Platform(
                "failed to allocate a unique temporary secret vault file".to_owned(),
            ));
        };
        let Some(mut file) = temp_file else {
            let _ = fs::remove_file(&temp_path);
            return Err(WindowsError::Platform(
                "temporary secret vault file handle missing".to_owned(),
            ));
        };
        let write_result = (|| -> Result<(), WindowsError> {
            file.write_all(&bytes).map_err(|error| {
                WindowsError::Platform(format!(
                    "failed to write temporary secret vault file: {error}"
                ))
            })?;
            file.flush().map_err(|error| {
                WindowsError::Platform(format!(
                    "failed to flush temporary secret vault file: {error}"
                ))
            })?;
            file.sync_all().map_err(|error| {
                WindowsError::Platform(format!(
                    "failed to sync temporary secret vault file: {error}"
                ))
            })?;
            drop(file);
            // Rust's `fs::rename` uses MoveFileExW(MOVEFILE_REPLACE_EXISTING)
            // on Windows, so an existing target is replaced atomically.
            fs::rename(&temp_path, &self.path).map_err(|error| {
                WindowsError::Platform(format!(
                    "failed to replace secret vault {}: {error}",
                    self.path.display()
                ))
            })?;
            Ok(())
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&temp_path);
        }
        write_result
    }
}

fn validate_name(name: &str) -> Result<(), WindowsError> {
    if name.trim().is_empty() {
        return Err(WindowsError::InvalidInput(
            "secret name must not be empty".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct XorProtector;

    impl SecretProtector for XorProtector {
        fn protect(&self, plaintext: &[u8]) -> Result<Vec<u8>, WindowsError> {
            Ok(plaintext.iter().map(|byte| byte ^ 0x5A).collect())
        }

        fn unprotect(&self, ciphertext: &[u8]) -> Result<Vec<u8>, WindowsError> {
            Ok(ciphertext.iter().map(|byte| byte ^ 0x5A).collect())
        }
    }

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "dive-windows-dpapi-mock-{label}-{}-{nanos}",
            std::process::id()
        ))
    }

    fn mock_vault(label: &str) -> (PathBuf, EncryptedSecretVault) {
        let dir = temp_dir(label);
        let path = dir.join("nested").join("secrets.json");
        let vault = EncryptedSecretVault::new(&path, Arc::new(XorProtector));
        (dir, vault)
    }

    #[test]
    fn vault_crud_and_missing_file_behavior() {
        let (dir, vault) = mock_vault("crud");
        assert_eq!(vault.get("api_key").expect("missing get"), None);
        assert_eq!(
            vault.list_keys().expect("missing list"),
            Vec::<String>::new()
        );
        assert!(!vault.remove("api_key").expect("missing remove"));

        vault.set("api_key", "plain-secret-一").expect("set");
        vault
            .set("workspace_id", "ws-secret-二")
            .expect("set second");
        assert_eq!(
            vault.get("api_key").expect("get"),
            Some("plain-secret-一".to_owned())
        );
        assert_eq!(
            vault.list_keys().expect("list"),
            vec!["api_key".to_owned(), "workspace_id".to_owned()]
        );

        // Overwrite must atomically replace the existing target file.
        vault
            .set("api_key", "updated-secret-三")
            .expect("overwrite");
        assert_eq!(
            vault.get("api_key").expect("get updated"),
            Some("updated-secret-三".to_owned())
        );
        assert_eq!(vault.list_keys().expect("list").len(), 2);

        assert!(vault.remove("api_key").expect("remove"));
        assert_eq!(vault.get("api_key").expect("get removed"), None);
        assert!(!vault.remove("api_key").expect("remove second time"));
        assert_eq!(
            vault.list_keys().expect("list remaining"),
            vec!["workspace_id".to_owned()]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn vault_rejects_empty_name_and_secret() {
        let (dir, vault) = mock_vault("validation");
        for name in ["", "   "] {
            let error = vault
                .set(name, "secret")
                .expect_err("empty name must be rejected");
            assert!(matches!(error, WindowsError::InvalidInput(_)));
            let error = vault
                .get(name)
                .expect_err("empty name lookup must be rejected");
            assert!(matches!(error, WindowsError::InvalidInput(_)));
            let error = vault
                .remove(name)
                .expect_err("empty name removal must be rejected");
            assert!(matches!(error, WindowsError::InvalidInput(_)));
        }
        for secret in ["", "   "] {
            let error = vault
                .set("api_key", secret)
                .expect_err("empty secret rejected");
            assert!(matches!(error, WindowsError::InvalidInput(_)));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn vault_file_contains_only_base64_ciphertext_and_version() {
        let (dir, vault) = mock_vault("format");
        let plaintext = "sk-file-secret-never-plain";
        vault.set("api_key", plaintext).expect("set");
        let raw = fs::read_to_string(dir.join("nested").join("secrets.json")).expect("read file");
        assert!(!raw.contains(plaintext));
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("valid json");
        assert_eq!(parsed["version"], 1);
        let encoded = parsed["entries"]["api_key"].as_str().expect("base64 entry");
        assert_eq!(
            encoded,
            STANDARD.encode(XorProtector.protect(plaintext.as_bytes()).expect("protect"))
        );
        assert_eq!(
            vault.get("api_key").expect("get"),
            Some(plaintext.to_owned())
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn vault_debug_never_contains_plaintext_or_ciphertext() {
        let (dir, vault) = mock_vault("debug");
        let plaintext = "debug-super-secret";
        vault.set("api_key", plaintext).expect("set");
        let raw = fs::read_to_string(dir.join("nested").join("secrets.json")).expect("read file");
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("json");
        let ciphertext_b64 = parsed["entries"]["api_key"]
            .as_str()
            .expect("entry")
            .to_owned();
        let debug = format!("{vault:?}");
        assert!(debug.contains("path"));
        assert!(debug.contains("protector_present"));
        assert!(!debug.contains(plaintext));
        assert!(!debug.contains(&ciphertext_b64));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_vault_path_uses_appdata_when_present() {
        if let Some(path) = EncryptedSecretVault::default_vault_path() {
            assert!(path.ends_with(Path::new("ClawerDive").join("secrets.json")));
        }
    }
}
