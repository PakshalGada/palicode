//! Model catalog: context limits, capabilities, and reference pricing.
//!
//! The embedded catalog in `assets/models.json` is always available. A cached
//! copy fetched from models.dev can supplement and override it; if the cache is
//! missing or malformed, the embedded catalog is used unchanged.
//!
//! Entries are matched case-insensitively against substrings of the model id, so
//! provider prefixes (`anthropic/`, `openai/`, `ollama/`) and date suffixes still
//! match. Prices are USD per million tokens and are reference values: configure
//! `general.input_cost_per_mtok` / `general.output_cost_per_mtok` to override
//! them for a negotiated or local rate.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, OnceLock, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

pub const MODELS_DEV_URL: &str = "https://models.dev/api.json";
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a models.dev cache stays fresh before a background refresh runs.
pub const AUTO_REFRESH_AGE: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ModelInfo {
    /// Lowercase substring matched against the model id.
    pub pattern: String,
    pub provider: String,
    pub context: u64,
    pub max_output: u64,
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub tools: bool,
    pub vision: bool,
    pub reasoning: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pricing {
    pub input_per_mtok: f64,
    pub output_per_mtok: f64,
    pub cache_read_per_mtok: f64,
    pub cache_write_per_mtok: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TokenUsage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CatalogCache {
    source: String,
    fetched_at: i64,
    models: Vec<ModelInfo>,
}

#[derive(Debug, Clone)]
pub struct RefreshReport {
    pub models: usize,
    pub source: String,
    pub cache_path: PathBuf,
}

static EMBEDDED: OnceLock<Vec<ModelInfo>> = OnceLock::new();
static CATALOG: LazyLock<RwLock<Vec<ModelInfo>>> = LazyLock::new(|| RwLock::new(load_effective()));

fn embedded_catalog() -> &'static [ModelInfo] {
    EMBEDDED.get_or_init(|| {
        serde_json::from_str(include_str!("../assets/models.json"))
            .expect("embedded model catalog must be valid JSON")
    })
}

/// Current effective catalog (cached models first, then embedded fallbacks).
///
/// This returns a snapshot so callers never hold a lock across async work.
pub fn catalog() -> Vec<ModelInfo> {
    CATALOG
        .read()
        .map(|catalog| catalog.clone())
        .unwrap_or_else(|_| load_effective())
}

/// Re-read the cache and rebuild the in-memory catalog. Called by
/// `palicode models --refresh` so the same process sees the new data.
pub fn reload_catalog() {
    let merged = load_effective();
    match CATALOG.write() {
        Ok(mut catalog) => *catalog = merged,
        Err(err) => warn!(error = %err, "cannot update the in-memory model catalog"),
    }
}

pub fn cache_path() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("PALICODE_MODELS_CACHE")
        && !path.is_empty()
    {
        return Ok(PathBuf::from(path));
    }
    let base = dirs::data_local_dir().context("cannot determine local data directory")?;
    Ok(base.join("palicode").join("models.dev.json"))
}

/// True when the cache is missing, malformed, or older than `max_age`.
///
/// Uses the file's modification time so startup never has to parse the
/// multi-megabyte models.dev document just to decide whether to refresh.
fn cache_is_stale_at(path: &Path, max_age: Duration) -> bool {
    let Ok(modified) = std::fs::metadata(path).and_then(|meta| meta.modified()) else {
        return true;
    };
    match SystemTime::now().duration_since(modified) {
        Ok(age) => age > max_age,
        // A modification time in the future is clock skew, not a stale cache.
        Err(_) => false,
    }
}

/// True when the models.dev cache should be refreshed before it is trusted.
pub fn cache_is_stale(max_age: Duration) -> bool {
    cache_path().map_or(true, |path| cache_is_stale_at(&path, max_age))
}

/// Refresh models.dev in the background when the cache is missing or stale.
///
/// This never blocks startup and never fails the command: an offline or
/// rate-limited refresh leaves the cached/embedded catalog in place. Once the
/// fetch succeeds, [`reload_catalog`] swaps in the new data so later frames,
/// context meters, and `/cost` reports use it.
pub fn spawn_auto_refresh() {
    if !cache_is_stale(AUTO_REFRESH_AGE) {
        return;
    }
    static SPAWNED: AtomicBool = AtomicBool::new(false);
    if SPAWNED.swap(true, Ordering::SeqCst) {
        return;
    }
    let client = match crate::provider::build_client() {
        Ok(client) => client,
        Err(err) => {
            warn!(error = %err, "cannot build HTTP client for the model catalog refresh");
            return;
        }
    };
    tokio::spawn(async move {
        match refresh_models_dev(&client).await {
            Ok(report) => info!(
                models = report.models,
                path = %report.cache_path.display(),
                "refreshed the model catalog from models.dev"
            ),
            Err(err) => warn!(error = %err, "background model catalog refresh failed"),
        }
    });
}

pub fn models_dev_url() -> String {
    std::env::var("PALICODE_MODELS_DEV_URL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| MODELS_DEV_URL.to_string())
}

/// Fetch models.dev, normalize it, and atomically replace the cache.
///
/// The existing cache is left untouched on any failure, so an offline refresh
/// falls back to the last good catalog (and ultimately the embedded one).
pub async fn refresh_models_dev(client: &reqwest::Client) -> Result<RefreshReport> {
    refresh_from_url(client, &models_dev_url(), cache_path()?).await
}

/// Fetch a models.dev-compatible document and write it to `path`.
/// Public so tests and embedders can point at a mirror.
pub async fn refresh_from_url(
    client: &reqwest::Client,
    url: &str,
    path: PathBuf,
) -> Result<RefreshReport> {
    let response = client
        .get(url)
        .timeout(FETCH_TIMEOUT)
        .send()
        .await
        .with_context(|| format!("cannot reach models.dev at {url}"))?;
    let status = response.status();
    if !status.is_success() {
        bail!("models.dev returned HTTP {status}");
    }
    let value: Value = response
        .json()
        .await
        .context("models.dev returned invalid JSON")?;
    refresh_from_value(&value, url, path)
}

fn refresh_from_value(value: &Value, source: &str, path: PathBuf) -> Result<RefreshReport> {
    let models = parse_models_dev(value);
    if models.is_empty() {
        bail!("models.dev response contained no usable models");
    }
    save_cache(&path, source, &models)?;
    reload_catalog();
    info!(models = models.len(), path = %path.display(), "refreshed model catalog");
    Ok(RefreshReport {
        models: models.len(),
        source: source.to_string(),
        cache_path: path,
    })
}

fn load_effective() -> Vec<ModelInfo> {
    // Unit tests must stay deterministic and independent of any cache left in
    // the developer's data directory. Refresh parsing/cache tests call the
    // explicit `parse_*`/`read_cache` helpers instead.
    if cfg!(test) {
        return embedded_catalog().to_vec();
    }
    let cached = cache_path()
        .ok()
        .and_then(|path| match read_cache(&path) {
            Ok(cache) => cache,
            Err(err) => {
                warn!(path = %path.display(), error = %err, "ignoring invalid model catalog cache");
                None
            }
        })
        .unwrap_or_default();
    merge_catalogs(cached, embedded_catalog().to_vec())
}

fn merge_catalogs(cached: Vec<ModelInfo>, embedded: Vec<ModelInfo>) -> Vec<ModelInfo> {
    let mut merged: BTreeMap<String, ModelInfo> = BTreeMap::new();
    for info in embedded {
        merged.insert(info.pattern.clone(), info);
    }
    for info in cached {
        merged.insert(info.pattern.clone(), info);
    }
    let mut models: Vec<ModelInfo> = merged.into_values().collect();
    // Longer patterns are more specific and must win substring matching.
    models.sort_by(|left, right| {
        right
            .pattern
            .len()
            .cmp(&left.pattern.len())
            .then_with(|| left.pattern.cmp(&right.pattern))
    });
    models
}

fn parse_models_dev(value: &Value) -> Vec<ModelInfo> {
    let Some(providers) = value.as_object() else {
        return Vec::new();
    };

    let mut prefixed: Vec<ModelInfo> = Vec::new();
    let mut bare: BTreeMap<String, Vec<ModelInfo>> = BTreeMap::new();

    for (provider_id, provider) in providers {
        let Some(models) = provider.get("models").and_then(Value::as_object) else {
            continue;
        };
        for (model_key, model) in models {
            let context = model
                .pointer("/limit/context")
                .and_then(number_u64)
                .unwrap_or(0);
            if context == 0 {
                continue;
            }
            let id = model
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or(model_key)
                .trim()
                .to_ascii_lowercase();
            if id.is_empty() {
                continue;
            }
            let provider_id = provider_id.trim().to_ascii_lowercase();
            let info = ModelInfo {
                pattern: format!("{provider_id}/{id}"),
                provider: provider_id.clone(),
                context,
                max_output: model
                    .pointer("/limit/output")
                    .and_then(number_u64)
                    .unwrap_or(0),
                input: model
                    .pointer("/cost/input")
                    .and_then(number_f64)
                    .unwrap_or(0.0),
                output: model
                    .pointer("/cost/output")
                    .and_then(number_f64)
                    .unwrap_or(0.0),
                cache_read: model
                    .pointer("/cost/cache_read")
                    .and_then(number_f64)
                    .unwrap_or(0.0),
                cache_write: model
                    .pointer("/cost/cache_write")
                    .and_then(number_f64)
                    .unwrap_or(0.0),
                tools: model
                    .get("tool_call")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                vision: model
                    .pointer("/modalities/input")
                    .and_then(Value::as_array)
                    .is_some_and(|inputs| {
                        inputs.iter().any(|input| input.as_str() == Some("image"))
                    }),
                reasoning: model
                    .get("reasoning")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            };
            prefixed.push(info.clone());
            let bare_info = ModelInfo {
                pattern: id.clone(),
                ..info
            };
            bare.entry(id).or_default().push(bare_info);
        }
    }

    // A bare model id is useful only when it is unambiguous across providers.
    prefixed.extend(
        bare.into_values()
            .filter_map(|entries| (entries.len() == 1).then(|| entries[0].clone())),
    );
    prefixed.sort_by(|left, right| {
        right
            .pattern
            .len()
            .cmp(&left.pattern.len())
            .then_with(|| left.pattern.cmp(&right.pattern))
    });
    prefixed
}

fn read_cache_file(path: &Path) -> Result<Option<CatalogCache>> {
    if !path.is_file() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read model catalog cache {}", path.display()))?;
    let cache: CatalogCache = serde_json::from_str(&text)
        .with_context(|| format!("invalid model catalog cache {}", path.display()))?;
    Ok(Some(cache))
}

fn read_cache(path: &Path) -> Result<Option<Vec<ModelInfo>>> {
    Ok(read_cache_file(path)?.map(|cache| cache.models))
}

fn save_cache(path: &Path, source: &str, models: &[ModelInfo]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let cache = CatalogCache {
        source: source.to_string(),
        fetched_at: now_epoch(),
        models: models.to_vec(),
    };
    let text = serde_json::to_vec_pretty(&cache).context("cannot encode model catalog cache")?;
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&temp, text).with_context(|| format!("cannot write {}", temp.display()))?;
    std::fs::rename(&temp, path).with_context(|| format!("cannot replace {}", path.display()))?;
    Ok(())
}

fn number_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_i64().and_then(|number| u64::try_from(number).ok()))
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

fn number_f64(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_i64().map(|number| number as f64))
        .or_else(|| value.as_u64().map(|number| number as f64))
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn find<'a>(models: &'a [ModelInfo], provider: Option<&str>, model: &str) -> Option<&'a ModelInfo> {
    let needle = model.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return None;
    }
    // Model ids are commonly bare (`claude-sonnet-5-5`) while the catalog also
    // stores provider-prefixed patterns from models.dev
    // (`opencode/claude-sonnet-5-5`). Compare the model part separately so
    // either form resolves.
    let bare = needle.rsplit('/').next().unwrap_or(&needle);
    let provider = provider
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty());

    let mut best: Option<(u8, usize, &'a ModelInfo)> = None;
    for info in models {
        let pattern = info.pattern.as_str();
        let pattern_bare = pattern.rsplit('/').next().unwrap_or(pattern);
        let score = if pattern == needle {
            0
        } else if provider
            .as_deref()
            .is_some_and(|name| pattern == format!("{name}/{bare}"))
        {
            1
        } else if pattern_bare == bare {
            2
        } else if pattern_bare.ends_with(bare) || bare.ends_with(pattern_bare) {
            3
        } else if bare.contains(pattern_bare) {
            4
        } else {
            continue;
        };
        // Lower scores are more specific. Break ties toward the longer pattern
        // so `claude-sonnet-5-5` wins over `claude-sonnet-5` and `claude`.
        let better = match best {
            None => true,
            Some((best_score, best_len, _)) => {
                score < best_score || (score == best_score && pattern.len() > best_len)
            }
        };
        if better {
            best = Some((score, pattern.len(), info));
        }
    }
    best.map(|(_, _, info)| info)
}

pub fn lookup(model: &str) -> Option<ModelInfo> {
    lookup_for(None, model)
}

/// Catalog lookup that prefers the entry for a known provider.
///
/// models.dev stores one pattern per provider, so an explicit provider avoids
/// guessing which provider's context limit applies to a bare model id.
pub fn lookup_for(provider: Option<&str>, model: &str) -> Option<ModelInfo> {
    CATALOG
        .read()
        .ok()
        .and_then(|catalog| find(&catalog, provider, model).cloned())
}

pub fn context_window(model: &str) -> Option<u64> {
    lookup(model).map(|info| info.context)
}

pub fn context_window_for(provider: Option<&str>, model: &str) -> Option<u64> {
    lookup_for(provider, model).map(|info| info.context)
}

pub fn max_output(model: &str) -> Option<u64> {
    lookup(model).map(|info| info.max_output)
}

pub fn max_output_for(provider: Option<&str>, model: &str) -> Option<u64> {
    lookup_for(provider, model).map(|info| info.max_output)
}

pub fn supports_tools(model: &str) -> bool {
    lookup(model).is_some_and(|info| info.tools)
}

pub fn supports_vision(model: &str) -> bool {
    lookup(model).is_some_and(|info| info.vision)
}

pub fn supports_reasoning(model: &str) -> bool {
    lookup(model).is_some_and(|info| info.reasoning)
}

pub fn pricing(model: &str) -> Option<Pricing> {
    pricing_for(None, model)
}

pub fn pricing_for(provider: Option<&str>, model: &str) -> Option<Pricing> {
    lookup_for(provider, model).map(|info| Pricing {
        input_per_mtok: info.input,
        output_per_mtok: info.output,
        cache_read_per_mtok: info.cache_read,
        cache_write_per_mtok: info.cache_write,
    })
}

/// Estimate a session cost. A non-zero `input_override` or `output_override`
/// wins over the catalog, so explicit config always takes precedence.
pub fn estimate_cost(
    model: &str,
    usage: TokenUsage,
    input_override: f64,
    output_override: f64,
) -> f64 {
    estimate_cost_for(None, model, usage, input_override, output_override)
}

pub fn estimate_cost_for(
    provider: Option<&str>,
    model: &str,
    usage: TokenUsage,
    input_override: f64,
    output_override: f64,
) -> f64 {
    let catalog_pricing = pricing_for(provider, model);
    let input_rate = if input_override > 0.0 {
        input_override
    } else {
        catalog_pricing.map(|p| p.input_per_mtok).unwrap_or(0.0)
    };
    let output_rate = if output_override > 0.0 {
        output_override
    } else {
        catalog_pricing.map(|p| p.output_per_mtok).unwrap_or(0.0)
    };
    let cache_read_rate = catalog_pricing
        .map(|p| p.cache_read_per_mtok)
        .unwrap_or(0.0);
    let cache_write_rate = catalog_pricing
        .map(|p| p.cache_write_per_mtok)
        .unwrap_or(0.0);
    usage.input as f64 / 1_000_000.0 * input_rate
        + usage.output as f64 / 1_000_000.0 * output_rate
        + usage.cache_read as f64 / 1_000_000.0 * cache_read_rate
        + usage.cache_write as f64 / 1_000_000.0 * cache_write_rate
}

/// Human-readable rates for `/cost` and the status line.
pub fn format_pricing(model: &str, input_override: f64, output_override: f64) -> String {
    format_pricing_for(None, model, input_override, output_override)
}

pub fn format_pricing_for(
    provider: Option<&str>,
    model: &str,
    input_override: f64,
    output_override: f64,
) -> String {
    match pricing_for(provider, model) {
        Some(pricing) => {
            let input = if input_override > 0.0 {
                input_override
            } else {
                pricing.input_per_mtok
            };
            let output = if output_override > 0.0 {
                output_override
            } else {
                pricing.output_per_mtok
            };
            if pricing.cache_read_per_mtok > 0.0 {
                format!(
                    "${input:.2}/M in · ${output:.2}/M out · ${:.2}/M cache read",
                    pricing.cache_read_per_mtok
                )
            } else {
                format!("${input:.2}/M in · ${output:.2}/M out")
            }
        }
        None if input_override > 0.0 || output_override > 0.0 => {
            format!("${input_override:.2}/M in · ${output_override:.2}/M out (configured)")
        }
        None => "pricing unknown (set general.input_cost_per_mtok)".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn embedded_lookup(model: &str) -> Option<&'static ModelInfo> {
        find(embedded_catalog(), None, model)
    }

    fn info(pattern: &str, context: u64) -> ModelInfo {
        ModelInfo {
            pattern: pattern.to_string(),
            provider: "test".to_string(),
            context,
            max_output: 1_000,
            input: 0.0,
            output: 0.0,
            cache_read: 0.0,
            cache_write: 0.0,
            tools: true,
            vision: false,
            reasoning: false,
        }
    }

    #[test]
    fn catalog_is_ordered_and_parses() {
        let catalog = embedded_catalog();
        assert!(catalog.len() >= 20);
        assert!(
            catalog
                .iter()
                .all(|info| info.pattern == info.pattern.to_lowercase())
        );
        assert!(catalog.iter().any(|info| info.pattern == "claude-sonnet-4"));
    }

    #[test]
    fn matches_prefixed_and_dated_model_ids() {
        let claude = embedded_lookup("anthropic/claude-sonnet-4-5-20250929").unwrap();
        assert_eq!(claude.context, 1_000_000);
        assert_eq!(claude.max_output, 64_000);
        assert!(claude.tools && claude.vision && claude.reasoning);

        let haiku = embedded_lookup("openrouter/anthropic/claude-haiku-4.5").unwrap();
        assert_eq!(haiku.context, 200_000);
        assert_eq!(haiku.input, 1.0);
    }

    #[test]
    fn opus_55_gets_the_long_context_window() {
        assert_eq!(
            embedded_lookup("claude-opus-5-5").map(|info| info.context),
            Some(1_000_000)
        );
        assert_eq!(
            embedded_lookup("fable-preview").map(|info| info.context),
            Some(1_000_000)
        );
        assert_eq!(
            embedded_lookup("claude-sonnet-4-5").map(|info| info.context),
            Some(1_000_000)
        );
        assert_eq!(
            embedded_lookup("gpt-5.1").map(|info| info.context),
            Some(1_000_000)
        );
        assert_eq!(
            embedded_lookup("qwen3.5:9b").map(|info| info.context),
            Some(1_000_000)
        );
        assert_eq!(
            embedded_lookup("claude-opus-4-1").map(|info| info.context),
            Some(200_000)
        );
    }

    #[test]
    fn pricing_exposes_input_output_and_cache_rates() {
        let sonnet = embedded_lookup("claude-sonnet-4-5").map(|info| Pricing {
            input_per_mtok: info.input,
            output_per_mtok: info.output,
            cache_read_per_mtok: info.cache_read,
            cache_write_per_mtok: info.cache_write,
        });
        let sonnet = sonnet.unwrap();
        assert_eq!(sonnet.input_per_mtok, 3.0);
        assert_eq!(sonnet.output_per_mtok, 15.0);
        assert_eq!(sonnet.cache_read_per_mtok, 0.3);
        assert_eq!(sonnet.cache_write_per_mtok, 3.75);

        let gpt = embedded_lookup("openai/gpt-5").map(|info| Pricing {
            input_per_mtok: info.input,
            output_per_mtok: info.output,
            cache_read_per_mtok: info.cache_read,
            cache_write_per_mtok: info.cache_write,
        });
        let gpt = gpt.unwrap();
        assert_eq!(gpt.input_per_mtok, 1.25);
        assert_eq!(gpt.output_per_mtok, 10.0);
    }

    #[test]
    fn unknown_models_have_no_catalog_entry() {
        assert!(embedded_lookup("totally-unknown-model").is_none());
        assert_eq!(
            embedded_lookup("totally-unknown-model").map(|info| info.context),
            None
        );
    }

    #[test]
    fn provider_prefixed_patterns_match_bare_model_ids() {
        let models = vec![
            info("opencode/longcat-2.5-free", 1_000_000),
            info("opencode/claude-sonnet-5-5", 1_000_000),
            info("anthropic/claude-sonnet-5-5", 1_000_000),
        ];
        assert_eq!(
            find(&models, Some("opencode"), "longcat-2.5-free").map(|info| info.context),
            Some(1_000_000)
        );
        // A known provider picks its own entry even when the id is bare.
        assert_eq!(
            find(&models, Some("opencode"), "claude-sonnet-5-5").map(|info| info.context),
            Some(1_000_000)
        );
        // Without a provider hint the suffix still resolves.
        assert_eq!(
            find(&models, None, "longcat-2.5-free").map(|info| info.context),
            Some(1_000_000)
        );
    }

    #[test]
    fn specific_patterns_beat_generic_families() {
        let models = vec![
            info("claude", 200_000),
            info("claude-fable-5", 1_000_000),
            info("gpt-5", 400_000),
            info("gpt-5.5", 1_050_000),
        ];
        assert_eq!(
            find(&models, None, "claude-fable-5-2").map(|info| info.context),
            Some(1_000_000)
        );
        assert_eq!(
            find(&models, None, "gpt-5.5").map(|info| info.context),
            Some(1_050_000)
        );
        assert_eq!(
            find(&models, None, "gpt-5").map(|info| info.context),
            Some(400_000)
        );
    }

    #[test]
    fn embedded_catalog_covers_current_cloud_models() {
        for (model, context) in [
            ("claude-sonnet-5-5", 1_000_000),
            ("claude-haiku-5-5", 1_000_000),
            ("claude-fable-5-2", 1_000_000),
            ("gpt-5.5", 1_050_000),
            ("gpt-6-sol", 1_050_000),
            ("grok-4.7", 500_000),
            ("glm-5.3", 1_000_000),
            ("kimi-k3", 1_048_576),
            ("deepseek-v4.1-flash", 1_000_000),
            ("longcat-2.5-free", 1_000_000),
            ("minimax-m3", 512_000),
            ("mistral-large-4", 524_288),
            ("qwen3.8-max", 262_144),
        ] {
            assert_eq!(
                embedded_lookup(model).map(|info| info.context),
                Some(context),
                "wrong context for {model}"
            );
        }
    }

    #[test]
    fn stale_cache_is_detected() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("models.dev.json");
        assert!(cache_is_stale_at(&path, Duration::from_secs(60)));

        save_cache(&path, "mock", &[]).unwrap();
        assert!(!cache_is_stale_at(&path, Duration::from_secs(60)));

        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(120))
            .unwrap();
        assert!(cache_is_stale_at(&path, Duration::from_secs(60)));
    }

    #[test]
    fn estimates_cost_with_catalog_rates_and_overrides() {
        let usage = TokenUsage {
            input: 1_000_000,
            output: 1_000_000,
            cache_read: 1_000_000,
            cache_write: 0,
        };
        let cost = estimate_cost("claude-sonnet-4-5", usage, 0.0, 0.0);
        assert!((cost - 18.3).abs() < 1e-9, "got {cost}");

        let overridden = estimate_cost("claude-sonnet-4-5", usage, 1.0, 2.0);
        assert!((overridden - 3.3).abs() < 1e-9, "got {overridden}");

        let unknown = estimate_cost("totally-unknown-model", usage, 0.0, 0.0);
        assert_eq!(unknown, 0.0);
    }

    #[test]
    fn formats_pricing_for_known_and_unknown_models() {
        let text = format_pricing("claude-sonnet-4-5", 0.0, 0.0);
        assert!(text.contains("3.00/M in"));
        assert!(text.contains("cache read"));
        let unknown = format_pricing("unknown-model", 0.0, 0.0);
        assert!(unknown.contains("pricing unknown"));
    }

    #[test]
    fn parses_models_dev_context_pricing_and_capabilities() {
        let value = serde_json::json!({
            "acme": {
                "id": "acme",
                "models": {
                    "coder-1": {
                        "id": "coder-1",
                        "tool_call": true,
                        "reasoning": true,
                        "modalities": {"input": ["text", "image"]},
                        "limit": {"context": 262144, "output": 65536},
                        "cost": {"input": 2.5, "output": 10.0, "cache_read": 0.25, "cache_write": 3.0}
                    },
                    "embed-1": {
                        "id": "embed-1",
                        "limit": {"context": 0}
                    }
                }
            }
        });
        let models = parse_models_dev(&value);
        assert_eq!(models.len(), 2, "prefixed + unambiguous bare pattern");
        let coder = models
            .iter()
            .find(|info| info.pattern == "acme/coder-1")
            .unwrap();
        assert_eq!(coder.context, 262_144);
        assert_eq!(coder.max_output, 65_536);
        assert_eq!(coder.input, 2.5);
        assert_eq!(coder.output, 10.0);
        assert_eq!(coder.cache_read, 0.25);
        assert!(coder.tools && coder.vision && coder.reasoning);
        assert!(models.iter().any(|info| info.pattern == "coder-1"));
        assert!(!models.iter().any(|info| info.pattern == "embed-1"));
    }

    #[test]
    fn merge_prefers_cached_and_orders_specific_patterns_first() {
        let embedded = vec![ModelInfo {
            pattern: "claude".to_string(),
            provider: "anthropic".to_string(),
            context: 100,
            max_output: 10,
            input: 1.0,
            output: 2.0,
            cache_read: 0.0,
            cache_write: 0.0,
            tools: true,
            vision: false,
            reasoning: false,
        }];
        let cached = vec![ModelInfo {
            pattern: "claude-sonnet-4-5".to_string(),
            provider: "anthropic".to_string(),
            context: 1_000_000,
            max_output: 64_000,
            input: 3.0,
            output: 15.0,
            cache_read: 0.3,
            cache_write: 3.75,
            tools: true,
            vision: true,
            reasoning: true,
        }];
        let merged = merge_catalogs(cached, embedded);
        assert_eq!(merged[0].pattern, "claude-sonnet-4-5");
        let found = find(&merged, None, "claude-sonnet-4-5-20260101").unwrap();
        assert_eq!(found.context, 1_000_000);
    }

    #[tokio::test]
    async fn refresh_fetches_normalizes_and_caches_models_dev() {
        let app = axum::Router::new()
            .route(
                "/api.json",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({
                        "acme": {
                            "id": "acme",
                            "models": {
                                "coder-2": {
                                    "id": "coder-2",
                                    "tool_call": true,
                                    "reasoning": true,
                                    "modalities": {"input": ["text", "image"]},
                                    "limit": {"context": 200000, "output": 32000},
                                    "cost": {"input": 4.0, "output": 12.0, "cache_read": 0.4}
                                }
                            }
                        }
                    }))
                }),
            )
            .route(
                "/fail",
                axum::routing::get(|| async { axum::http::StatusCode::INTERNAL_SERVER_ERROR }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let base = format!("http://{address}");
        let dir = tempdir().unwrap();
        let path = dir.path().join("models.dev.json");
        let client = reqwest::Client::new();

        let report = refresh_from_url(&client, &format!("{base}/api.json"), path.clone())
            .await
            .unwrap();
        assert_eq!(report.models, 2);
        let cached = read_cache(&path).unwrap().unwrap();
        let coder = cached
            .iter()
            .find(|info| info.pattern == "acme/coder-2")
            .unwrap();
        assert_eq!(coder.context, 200_000);
        assert_eq!(coder.input, 4.0);
        assert!(coder.vision && coder.tools && coder.reasoning);

        // A failed refresh must leave the last good cache untouched.
        let error = refresh_from_url(&client, &format!("{base}/fail"), path.clone())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("HTTP 500"));
        let after_failure = read_cache(&path).unwrap().unwrap();
        assert_eq!(after_failure.len(), cached.len());
        assert!(
            after_failure
                .iter()
                .any(|info| info.pattern == "acme/coder-2")
        );
    }

    #[test]
    fn cache_round_trips_and_invalid_cache_is_rejected() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("nested").join("models.dev.json");
        let models = vec![ModelInfo {
            pattern: "acme/coder".to_string(),
            provider: "acme".to_string(),
            context: 1234,
            max_output: 100,
            input: 1.0,
            output: 2.0,
            cache_read: 0.1,
            cache_write: 0.2,
            tools: true,
            vision: false,
            reasoning: true,
        }];
        save_cache(&path, "mock", &models).unwrap();
        let loaded = read_cache(&path).unwrap().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].pattern, "acme/coder");

        std::fs::write(&path, "not json").unwrap();
        assert!(read_cache(&path).is_err());
    }
}
