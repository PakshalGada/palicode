//! Provider credentials stored outside config.toml.
//!
//! The file is written with user-only permissions (0600 on Unix) and never
//! serialized into `palicode config --show`. Environment variables still take
//! precedence over stored keys.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use tracing::warn;

pub const OPENCODE_PROVIDER: &str = "opencode";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Credentials {
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderCredential>,
    /// OAuth/access tokens keyed by MCP server name.
    #[serde(default)]
    pub mcp: BTreeMap<String, McpCredential>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpCredential {
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    /// Unix timestamp when the access token expires, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProviderCredential {
    #[serde(default)]
    pub api_key: String,
    /// OAuth access/refresh token pair, when the provider was connected with
    /// `palicode auth login` instead of a pasted API key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth: Option<OAuthCredential>,
}

impl ProviderCredential {
    /// The usable bearer credential: an explicit API key wins, otherwise the
    /// OAuth access token.
    pub fn token(&self) -> Option<&str> {
        let key = self.api_key.trim();
        if !key.is_empty() {
            return Some(key);
        }
        self.oauth
            .as_ref()
            .map(|oauth| oauth.access_token.trim())
            .filter(|token| !token.is_empty())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthCredential {
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    /// Unix timestamp when the access token expires, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    pub token_url: String,
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

pub fn path() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("PALICODE_CREDENTIALS")
        && !path.is_empty()
    {
        return Ok(PathBuf::from(path));
    }
    let base = dirs::config_dir().context("cannot determine config directory")?;
    Ok(base.join("palicode").join("credentials.toml"))
}

pub fn load() -> Result<Credentials> {
    load_from(&path()?)
}

pub fn load_from(path: &Path) -> Result<Credentials> {
    if !path.is_file() {
        return Ok(Credentials::default());
    }
    warn_if_permissions_are_loose(path);
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read credentials {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("invalid credentials file {}", path.display()))
}

/// Read a stored key for `provider`, ignoring (and warning about) a broken file.
pub fn key_for(provider: &str) -> Option<String> {
    match load() {
        Ok(credentials) => credentials
            .providers
            .get(provider)
            .and_then(ProviderCredential::token)
            .map(str::to_string),
        Err(err) => {
            warn!(error = %err, "cannot read stored credentials");
            None
        }
    }
}

pub fn oauth_for(provider: &str) -> Option<OAuthCredential> {
    match load() {
        Ok(credentials) => credentials
            .providers
            .get(provider)
            .and_then(|entry| entry.oauth.clone()),
        Err(err) => {
            warn!(error = %err, "cannot read stored OAuth credentials");
            None
        }
    }
}

pub fn set_oauth(provider: &str, oauth: OAuthCredential) -> Result<PathBuf> {
    if oauth.access_token.trim().is_empty() {
        anyhow::bail!("OAuth access token must not be empty");
    }
    let path = path()?;
    let mut credentials = load_from(&path)?;
    credentials.providers.insert(
        provider.to_string(),
        ProviderCredential {
            api_key: String::new(),
            oauth: Some(oauth),
        },
    );
    save_to(&path, &credentials)?;
    Ok(path)
}

pub fn set_key(provider: &str, api_key: &str) -> Result<PathBuf> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        anyhow::bail!("API key must not be empty");
    }
    let path = path()?;
    let mut credentials = load_from(&path)?;
    credentials.providers.insert(
        provider.to_string(),
        ProviderCredential {
            api_key: api_key.to_string(),
            oauth: None,
        },
    );
    save_to(&path, &credentials)?;
    Ok(path)
}

pub fn remove_key(provider: &str) -> Result<PathBuf> {
    let path = path()?;
    let mut credentials = load_from(&path)?;
    credentials.providers.remove(provider);
    if credentials.is_empty() {
        if path.exists() {
            std::fs::remove_file(&path)
                .with_context(|| format!("cannot remove {}", path.display()))?;
        }
    } else {
        save_to(&path, &credentials)?;
    }
    Ok(path)
}

impl Credentials {
    pub fn is_empty(&self) -> bool {
        self.providers.is_empty() && self.mcp.is_empty()
    }
}

pub fn mcp_token_for(server: &str) -> Option<String> {
    mcp_credential_for(server).map(|credential| credential.access_token)
}

pub fn mcp_credential_for(server: &str) -> Option<McpCredential> {
    match load() {
        Ok(credentials) => credentials.mcp.get(server).cloned(),
        Err(err) => {
            warn!(error = %err, "cannot read stored MCP credentials");
            None
        }
    }
}

/// Replace an access token after a refresh, preserving the old refresh token
/// when the authorization server does not rotate it.
pub fn update_mcp_access_token(
    server: &str,
    access_token: &str,
    refresh_token: Option<&str>,
    expires_at: Option<i64>,
) -> Result<PathBuf> {
    let access_token = access_token.trim();
    if access_token.is_empty() {
        anyhow::bail!("MCP access token must not be empty");
    }
    let path = path()?;
    let mut credentials = load_from(&path)?;
    let existing_refresh = credentials
        .mcp
        .get(server)
        .and_then(|credential| credential.refresh_token.clone());
    credentials.mcp.insert(
        server.to_string(),
        McpCredential {
            access_token: access_token.to_string(),
            refresh_token: refresh_token
                .map(str::trim)
                .filter(|token| !token.is_empty())
                .map(str::to_string)
                .or(existing_refresh),
            expires_at,
        },
    );
    save_to(&path, &credentials)?;
    Ok(path)
}

pub fn set_mcp_token(
    server: &str,
    access_token: &str,
    refresh_token: Option<&str>,
    expires_at: Option<i64>,
) -> Result<PathBuf> {
    let access_token = access_token.trim();
    if access_token.is_empty() {
        anyhow::bail!("MCP access token must not be empty");
    }
    let path = path()?;
    let mut credentials = load_from(&path)?;
    credentials.mcp.insert(
        server.to_string(),
        McpCredential {
            access_token: access_token.to_string(),
            refresh_token: refresh_token
                .map(str::trim)
                .filter(|token| !token.is_empty())
                .map(str::to_string),
            expires_at,
        },
    );
    save_to(&path, &credentials)?;
    Ok(path)
}

pub fn remove_mcp_token(server: &str) -> Result<PathBuf> {
    let path = path()?;
    let mut credentials = load_from(&path)?;
    credentials.mcp.remove(server);
    if credentials.is_empty() {
        if path.exists() {
            std::fs::remove_file(&path)
                .with_context(|| format!("cannot remove {}", path.display()))?;
        }
    } else {
        save_to(&path, &credentials)?;
    }
    Ok(path)
}

pub fn has_key(provider: &str) -> bool {
    key_for(provider).is_some()
}

pub fn save_to(path: &Path, credentials: &Credentials) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("credentials path {} has no parent", path.display()))?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("cannot create {}", parent.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("cannot secure {}", parent.display()))?;
    }

    let text = toml::to_string_pretty(credentials).context("cannot serialize credentials")?;
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "credentials.toml".to_string());
    let temp = path.with_file_name(format!(".{file_name}.{}.tmp", std::process::id()));

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temp)
        .with_context(|| format!("cannot create {}", temp.display()))?;
    file.write_all(text.as_bytes())
        .with_context(|| format!("cannot write {}", temp.display()))?;
    file.sync_all()
        .with_context(|| format!("cannot sync {}", temp.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("cannot secure {}", temp.display()))?;
    }

    std::fs::rename(&temp, path).with_context(|| format!("cannot replace {}", path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("cannot secure {}", path.display()))?;
    }
    Ok(())
}

fn warn_if_permissions_are_loose(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(metadata) = std::fs::metadata(path) {
            let mode = metadata.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                warn!(
                    path = %path.display(),
                    mode = format!("{mode:o}"),
                    "credentials file is readable by other users; expected 0600"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn saves_loads_and_removes_keys() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config").join("credentials.toml");

        let mut credentials = Credentials::default();
        credentials.providers.insert(
            OPENCODE_PROVIDER.to_string(),
            ProviderCredential {
                api_key: "sk-test-123".to_string(),
                oauth: None,
            },
        );
        save_to(&path, &credentials).unwrap();

        let loaded = load_from(&path).unwrap();
        assert_eq!(loaded.providers[OPENCODE_PROVIDER].api_key, "sk-test-123");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            let parent_mode = std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(parent_mode, 0o700);
        }
    }

    #[test]
    fn stores_mcp_oauth_tokens_with_optional_refresh() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("credentials.toml");
        let mut credentials = Credentials::default();
        credentials.mcp.insert(
            "linear".to_string(),
            McpCredential {
                access_token: "mcp-access".to_string(),
                refresh_token: Some("mcp-refresh".to_string()),
                expires_at: Some(1_800_000_000),
            },
        );
        save_to(&path, &credentials).unwrap();
        let loaded = load_from(&path).unwrap();
        let token = loaded.mcp.get("linear").unwrap();
        assert_eq!(token.access_token, "mcp-access");
        assert_eq!(token.refresh_token.as_deref(), Some("mcp-refresh"));
        assert_eq!(token.expires_at, Some(1_800_000_000));
        assert!(!loaded.is_empty());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn oauth_access_token_takes_precedence_over_empty_api_key() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("credentials.toml");
        let mut credentials = Credentials::default();
        credentials.providers.insert(
            "xai".to_string(),
            ProviderCredential {
                api_key: String::new(),
                oauth: Some(OAuthCredential {
                    access_token: "oauth-access".to_string(),
                    refresh_token: Some("oauth-refresh".to_string()),
                    expires_at: Some(1_800_000_000),
                    token_url: "https://auth.x.ai/oauth2/token".to_string(),
                    client_id: "client".to_string(),
                    client_secret: None,
                    scope: Some("openid".to_string()),
                }),
            },
        );
        save_to(&path, &credentials).unwrap();

        let loaded = load_from(&path).unwrap();
        let entry = loaded.providers.get("xai").unwrap();
        assert_eq!(entry.api_key, "");
        assert_eq!(entry.oauth.as_ref().unwrap().access_token, "oauth-access");
        assert!(!loaded.is_empty());

        assert_eq!(entry.token(), Some("oauth-access"));
    }

    #[test]
    fn missing_file_is_empty() {
        let dir = tempdir().unwrap();
        let loaded = load_from(&dir.path().join("nope.toml")).unwrap();
        assert!(loaded.providers.is_empty());
    }

    #[test]
    fn malformed_file_errors() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("broken.toml");
        std::fs::write(&path, "not = [toml").unwrap();
        assert!(load_from(&path).is_err());
    }
}
