//! Self-update from GitHub Releases.
//!
//! The release workflow uploads one binary per target plus a matching
//! `.sha256` asset. `palicode update --check` compares tags; `palicode update`
//! downloads, verifies, and atomically replaces the current executable.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const REPOSITORY: &str = "PakshalGada/palicode";
const DEFAULT_API: &str = "https://api.github.com/repos/PakshalGada/palicode/releases/latest";
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_DOWNLOAD_BYTES: u64 = 200 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize)]
pub struct ReleaseInfo {
    pub tag_name: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub html_url: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
    #[serde(default)]
    pub size: u64,
}

#[derive(Debug, Clone)]
pub struct UpdateStatus {
    pub current: String,
    pub latest: String,
    pub update_available: bool,
    pub release: ReleaseInfo,
}

pub struct UpdateClient {
    api_url: String,
    http: reqwest::Client,
}

impl UpdateClient {
    pub fn new() -> Result<Self> {
        let api_url = std::env::var("PALICODE_UPDATE_API")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| DEFAULT_API.to_string());
        Ok(Self {
            api_url,
            http: reqwest::Client::builder()
                .user_agent(format!("palicode/{}", env!("CARGO_PKG_VERSION")))
                .connect_timeout(Duration::from_secs(10))
                .build()
                .context("cannot build update HTTP client")?,
        })
    }

    pub fn with_api_url(api_url: impl Into<String>) -> Self {
        Self {
            api_url: api_url.into(),
            http: reqwest::Client::new(),
        }
    }

    pub async fn check(&self) -> Result<UpdateStatus> {
        let release = self.latest_release().await?;
        let current = env!("CARGO_PKG_VERSION").to_string();
        let latest = release.tag_name.trim_start_matches('v').to_string();
        Ok(UpdateStatus {
            update_available: version_is_newer(&latest, &current),
            current,
            latest,
            release,
        })
    }

    pub async fn latest_release(&self) -> Result<ReleaseInfo> {
        let response = self
            .http
            .get(&self.api_url)
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .with_context(|| format!("cannot reach update API {}", self.api_url))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            bail!(
                "update API returned HTTP {status}: {}",
                body.chars().take(500).collect::<String>()
            );
        }
        response
            .json::<ReleaseInfo>()
            .await
            .context("invalid update API response")
    }

    /// Download, verify, and install a release asset for this platform.
    pub async fn install(&self, release: &ReleaseInfo, target: &Path) -> Result<PathBuf> {
        let asset_name = target_asset_name()?;
        let asset = release
            .assets
            .iter()
            .find(|asset| asset.name == asset_name)
            .with_context(|| format!("release {} has no asset '{asset_name}'", release.tag_name))?;
        let checksum_name = format!("{}.sha256", asset.name);
        let checksum_asset = release
            .assets
            .iter()
            .find(|candidate| candidate.name == checksum_name)
            .with_context(|| {
                format!(
                    "release {} has no checksum asset '{checksum_name}'",
                    release.tag_name
                )
            })?;
        if asset.size > MAX_DOWNLOAD_BYTES {
            bail!(
                "refusing to download {} bytes (limit {})",
                asset.size,
                MAX_DOWNLOAD_BYTES
            );
        }
        let expected = self
            .download_checksum(&checksum_asset.browser_download_url)
            .await?;
        let bytes = self.download(&asset.browser_download_url).await?;
        let actual = hex_sha256(&bytes);
        if actual != expected {
            bail!(
                "checksum mismatch for {}: expected {}, got {}",
                asset.name,
                expected,
                actual
            );
        }

        let parent = target.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
        let temp = target.with_extension(format!("update-{}", std::process::id()));
        std::fs::write(&temp, &bytes)
            .with_context(|| format!("cannot write {}", temp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o755))
                .with_context(|| format!("cannot make {} executable", temp.display()))?;
        }
        match std::fs::rename(&temp, target) {
            Ok(()) => {}
            Err(err) if cfg!(windows) => {
                let fallback = target.with_extension("new");
                std::fs::rename(&temp, &fallback).with_context(|| {
                    format!(
                        "cannot replace {} ({err}); wrote {}",
                        target.display(),
                        fallback.display()
                    )
                })?;
                bail!(
                    "cannot replace the running executable on Windows; the update was written to {}",
                    fallback.display()
                );
            }
            Err(err) => {
                let _ = std::fs::remove_file(&temp);
                return Err(err).with_context(|| format!("cannot replace {}", target.display()));
            }
        }
        Ok(target.to_path_buf())
    }

    async fn download_checksum(&self, url: &str) -> Result<String> {
        let text = self
            .http
            .get(url)
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .with_context(|| format!("cannot download checksum {url}"))?
            .error_for_status()
            .with_context(|| format!("checksum request failed for {url}"))?
            .text()
            .await
            .context("cannot read checksum response")?;
        text.split_whitespace()
            .next()
            .map(|value| value.to_ascii_lowercase())
            .filter(|value| value.len() == 64 && value.chars().all(|ch| ch.is_ascii_hexdigit()))
            .with_context(|| format!("invalid checksum file from {url}"))
    }

    async fn download(&self, url: &str) -> Result<Vec<u8>> {
        let response = self
            .http
            .get(url)
            .timeout(DOWNLOAD_TIMEOUT)
            .send()
            .await
            .with_context(|| format!("cannot download {url}"))?
            .error_for_status()
            .with_context(|| format!("download failed for {url}"))?;
        if response
            .content_length()
            .is_some_and(|size| size > MAX_DOWNLOAD_BYTES)
        {
            bail!("download from {url} exceeds the size limit");
        }
        let bytes = response.bytes().await.context("cannot read download")?;
        if bytes.len() as u64 > MAX_DOWNLOAD_BYTES {
            bail!("download from {url} exceeds the size limit");
        }
        Ok(bytes.to_vec())
    }
}

pub fn target_asset_name() -> Result<String> {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    let target = match (os, arch) {
        ("linux", "x86_64") => "x86_64-unknown-linux-gnu",
        ("linux", "aarch64") => "aarch64-unknown-linux-gnu",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("windows", "x86_64") => "x86_64-pc-windows-msvc",
        ("windows", "aarch64") => "aarch64-pc-windows-msvc",
        _ => bail!("no prebuilt palicode release for {os}/{arch}"),
    };
    Ok(if os == "windows" {
        format!("palicode-{target}.exe")
    } else {
        format!("palicode-{target}")
    })
}

pub fn current_exe() -> Result<PathBuf> {
    std::env::current_exe().context("cannot determine the current executable")
}

fn hex_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn version_is_newer(latest: &str, current: &str) -> bool {
    parse_version(latest) > parse_version(current)
}

fn parse_version(value: &str) -> (u64, u64, u64) {
    let mut parts = value
        .trim()
        .trim_start_matches('v')
        .split(['.', '-', '+'])
        .map(|part| part.parse::<u64>().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use axum::{Router, response::IntoResponse};
    use tempfile::tempdir;
    use tokio::net::TcpListener;

    async fn spawn(app: Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{address}")
    }

    #[test]
    fn compares_versions() {
        assert!(version_is_newer("0.7.0", "0.6.3"));
        assert!(version_is_newer("v1.0.0", "0.99.9"));
        assert!(!version_is_newer("0.6.3", "0.6.3"));
        assert!(!version_is_newer("0.5.0", "0.6.3"));
    }

    #[test]
    fn names_the_platform_asset() {
        let name = target_asset_name().unwrap();
        assert!(name.starts_with("palicode-"));
        if std::env::consts::OS == "windows" {
            assert!(name.ends_with(".exe"));
        }
    }

    #[tokio::test]
    async fn checks_and_verifies_a_release_download() {
        let payload = b"new palicode binary";
        let checksum = hex_sha256(payload);
        let release_checksum = checksum.clone();
        let checksum_route = checksum.clone();
        let app = Router::new()
            .route(
                "/release",
                get(move |headers: axum::http::HeaderMap| {
                    let checksum = release_checksum.clone();
                    async move {
                        let host = headers
                            .get(axum::http::header::HOST)
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or("127.0.0.1");
                        let base = format!("http://{host}");
                        axum::Json(serde_json::json!({
                            "tag_name": "v9.9.9",
                            "name": "Test release",
                            "assets": [
                                {
                                    "name": target_asset_name().unwrap(),
                                    "browser_download_url": format!("{base}/asset"),
                                    "size": payload.len()
                                },
                                {
                                    "name": format!("{}.sha256", target_asset_name().unwrap()),
                                    "browser_download_url": format!("{base}/checksum"),
                                    "size": checksum.len() + 2
                                }
                            ]
                        }))
                    }
                }),
            )
            .route(
                "/asset",
                get(move || async move { payload.to_vec().into_response() }),
            )
            .route(
                "/checksum",
                get(move || {
                    let checksum = checksum_route.clone();
                    async move { format!("{checksum}  palicode\n") }
                }),
            );
        let base = spawn(app).await;
        let client = UpdateClient::with_api_url(format!("{base}/release"));
        let status = client.check().await.unwrap();
        assert_eq!(status.latest, "9.9.9");
        assert!(status.update_available);

        let dir = tempdir().unwrap();
        let target = dir.path().join("palicode");
        client.install(&status.release, &target).await.unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), payload);
    }

    #[tokio::test]
    async fn rejects_a_checksum_mismatch() {
        let app = Router::new()
            .route(
                "/release",
                get(|headers: axum::http::HeaderMap| async move {
                    let host = headers
                        .get(axum::http::header::HOST)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("127.0.0.1");
                    let base = format!("http://{host}");
                    axum::Json(serde_json::json!({
                        "tag_name": "v9.9.9",
                        "assets": [
                            {"name": target_asset_name().unwrap(), "browser_download_url": format!("{base}/asset"), "size": 1},
                            {"name": format!("{}.sha256", target_asset_name().unwrap()), "browser_download_url": format!("{base}/checksum"), "size": 64}
                        ]
                    }))
                }),
            )
            .route("/asset", get(|| async { "binary".to_string() }))
            .route("/checksum", get(|| async { "0".repeat(64) }));
        let base = spawn(app).await;
        let client = UpdateClient::with_api_url(format!("{base}/release"));
        let status = client.check().await.unwrap();
        let dir = tempdir().unwrap();
        let target = dir.path().join("palicode");
        let error = client.install(&status.release, &target).await.unwrap_err();
        assert!(error.to_string().contains("checksum mismatch"));
        assert!(!target.exists());
    }
}
