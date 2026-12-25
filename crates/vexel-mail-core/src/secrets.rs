use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::config::AppConfig;
use crate::error::{CoreError, Result};
use crate::files::write_private;
use crate::i18n::tf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretStorageKind {
    SecretService,
    LocalProtectedFile,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct LocalSecretsFile {
    #[serde(default)]
    passwords: BTreeMap<String, String>,
}

/// Resolves and stores account secrets securely.
///
/// Lookup priority:
/// 1. Environment variable `VEXEL_MAIL_PASS_<UPPER_ALNUM_ACCOUNT_ID>`
/// 2. Explicit `password_cmd` from `config.toml` (e.g. `pass show mail/privat`)
/// 3. Freedesktop Secret Service (`secret-tool lookup service vexel-mail account <id>`)
/// 4. Local `0600` fallback file (`~/.config/vexel-mail/secrets.toml`)
pub struct CredentialStore {
    fallback_path: PathBuf,
}

impl Default for CredentialStore {
    fn default() -> Self {
        Self::new()
    }
}

impl CredentialStore {
    pub fn new() -> Self {
        let dir = AppConfig::default_config_path()
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        Self {
            fallback_path: dir.join("secrets.toml"),
        }
    }

    pub fn with_fallback_path(path: PathBuf) -> Self {
        Self {
            fallback_path: path,
        }
    }

    pub fn resolve_password(&self, account_id: &str, password_cmd: Option<&str>) -> Result<String> {
        // 1. Environment override
        let env_key = env_var_name(account_id);
        if let Ok(val) = std::env::var(&env_key) {
            if !val.is_empty() {
                return Ok(val);
            }
        }

        // 2. Explicit user password_cmd (pass, rbw, 1password, secret-tool, ...)
        if let Some(cmd) = password_cmd.map(str::trim).filter(|s| !s.is_empty()) {
            let output = Command::new("sh")
                .arg("-c")
                .arg(cmd)
                .stdin(Stdio::null())
                .output()?;
            if !output.status.success() {
                return Err(CoreError::Backend(format!(
                    "password_cmd failed with status {}",
                    output.status
                )));
            }
            let pw = String::from_utf8_lossy(&output.stdout)
                .trim_end_matches(['\r', '\n'])
                .to_string();
            if !pw.is_empty() {
                return Ok(pw);
            }
        }

        // 3. Freedesktop Secret Service via secret-tool (GNOME Keyring / KWallet / KeePassXC)
        if let Some(pw) = lookup_secret_tool(account_id) {
            return Ok(pw);
        }

        // 4. Local 0600 fallback file
        if self.fallback_path.is_file() {
            let raw = fs::read_to_string(&self.fallback_path)?;
            let parsed: LocalSecretsFile = toml::from_str(&raw)?;
            if let Some(pw) = parsed.passwords.get(account_id) {
                if !pw.is_empty() {
                    return Ok(pw.clone());
                }
            }
        }

        Err(CoreError::Backend(tf(
            "mail.core.secrets.no_password",
            &[("account", account_id), ("env", &env_key)],
        )))
    }

    pub fn store_password(&self, account_id: &str, password: &str) -> Result<SecretStorageKind> {
        if store_secret_tool(account_id, password) {
            return Ok(SecretStorageKind::SecretService);
        }

        self.store_password_local_file(account_id, password)?;
        Ok(SecretStorageKind::LocalProtectedFile)
    }

    pub fn store_password_local_file(&self, account_id: &str, password: &str) -> Result<()> {
        let mut data = if self.fallback_path.is_file() {
            let raw = fs::read_to_string(&self.fallback_path)?;
            // A corrupt file must not be treated as empty: that would wipe all other secrets.
            toml::from_str(&raw).map_err(|e| {
                CoreError::Backend(tf(
                    "mail.core.secrets.file_corrupt",
                    &[
                        ("path", &self.fallback_path.display().to_string()),
                        ("err", &e.to_string()),
                    ],
                ))
            })?
        } else {
            LocalSecretsFile::default()
        };
        data.passwords
            .insert(account_id.to_string(), password.to_string());
        let encoded = toml::to_string_pretty(&data)?;
        write_private(&self.fallback_path, encoded.as_bytes()).map_err(Into::into)
    }

    pub fn delete_password(&self, account_id: &str) {
        let _ = Command::new("secret-tool")
            .args(["clear", "service", "vexel-mail", "account", account_id])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();

        if self.fallback_path.is_file() {
            if let Ok(raw) = fs::read_to_string(&self.fallback_path) {
                if let Ok(mut data) = toml::from_str::<LocalSecretsFile>(&raw) {
                    if data.passwords.remove(account_id).is_some() {
                        if let Ok(encoded) = toml::to_string_pretty(&data) {
                            let _ = write_private(&self.fallback_path, encoded.as_bytes());
                        }
                    }
                }
            }
        }
    }
}

pub fn env_var_name(account_id: &str) -> String {
    let suffix: String = account_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("VEXEL_MAIL_PASS_{suffix}")
}

fn lookup_secret_tool(account_id: &str) -> Option<String> {
    let out = Command::new("secret-tool")
        .args(["lookup", "service", "vexel-mail", "account", account_id])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let pw = String::from_utf8_lossy(&out.stdout)
        .trim_end_matches(['\r', '\n'])
        .to_string();
    if pw.is_empty() {
        None
    } else {
        Some(pw)
    }
}

fn store_secret_tool(account_id: &str, password: &str) -> bool {
    let Ok(mut child) = Command::new("secret-tool")
        .args([
            "store",
            "--label",
            &format!("VEXEL Mail ({account_id})"),
            "service",
            "vexel-mail",
            "account",
            account_id,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        if stdin.write_all(password.as_bytes()).is_err() {
            return false;
        }
    }
    child.wait().map(|s| s.success()).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_and_reads_local_protected_secret() {
        let tmp = std::env::temp_dir().join(format!(
            "vexel-mail-secrets-test-{}.toml",
            std::process::id()
        ));
        let _ = fs::remove_file(&tmp);

        let store = CredentialStore::with_fallback_path(tmp.clone());
        store
            .store_password_local_file("acc-test", "geheim-123")
            .unwrap();
        let resolved = store.resolve_password("acc-test", None).unwrap();
        assert_eq!(resolved, "geheim-123");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&tmp).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let _ = fs::remove_file(&tmp);
    }
}
