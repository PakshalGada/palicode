//! `web_fetch` and optional `web_search`.
//!
//! Fetch responses are cached on disk; domain allow/deny lists are checked
//! before the request and again after redirects. Web search is disabled unless
//! `[web.search] enabled = true`.

use super::{Tool, ToolContext, ToolOutput, optional_u64, required_str, schema_object};
use crate::config::{WebConfig, WebSearchConfig};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

const MAX_TEXT_CHARS: usize = 120_000;

pub struct WebFetch;

#[async_trait]
impl Tool for WebFetch {
    fn name(&self) -> &'static str {
        "web_fetch"
    }

    fn description(&self) -> &'static str {
        "Fetch an HTTP(S) URL and return readable text (HTML is converted to text). \
         Results are cached briefly and subject to the configured domain rules."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "url": {"type": "string", "description": "Absolute http(s) URL."},
                "refresh": {
                    "type": "boolean",
                    "description": "Ignore the cache and fetch again. Default false."
                }
            }),
            &["url"],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let config = &ctx.web;
        if !config.enabled {
            bail!("web_fetch is disabled in config ([web] enabled = false)");
        }
        let url = normalize_url(required_str(&args, "url")?)?;
        let refresh = args
            .get("refresh")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let host = host_of(&url)?;
        check_domain(&host, config)?;

        if !refresh && let Some(text) = read_cache(&url, config.cache_ttl_secs) {
            return Ok(ToolOutput::text(format!(
                "url: {url}\nhost: {host}\ncache: hit\n\n{}",
                truncate(&text, MAX_TEXT_CHARS)
            )));
        }

        let client = reqwest::Client::builder()
            .user_agent(config.user_agent.clone())
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::limited(10))
            .build()
            .context("cannot build HTTP client")?;
        let response = client
            .get(&url)
            .send()
            .await
            .with_context(|| format!("cannot fetch {url}"))?;
        let status = response.status();
        if !status.is_success() {
            bail!("{url} returned HTTP {status}");
        }
        let final_url = response.url().to_string();
        let final_host = host_of(&final_url)?;
        check_domain(&final_host, config)?;
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        let bytes = response
            .bytes()
            .await
            .with_context(|| format!("cannot read response body from {url}"))?;
        if bytes.len() > config.max_bytes {
            bail!(
                "{url} returned {} bytes, above web.max_bytes ({})",
                bytes.len(),
                config.max_bytes
            );
        }
        let body = String::from_utf8_lossy(&bytes);
        let text = if content_type.contains("html")
            || body.trim_start().starts_with("<!doctype")
            || body.trim_start().starts_with("<html")
        {
            html_to_text(&body)
        } else {
            body.to_string()
        };
        let text = truncate(&collapse_blank_lines(&text), MAX_TEXT_CHARS);
        let _ = write_cache(&url, &text);
        Ok(ToolOutput::text(format!(
            "url: {url}\nfinal_url: {final_url}\nhost: {final_host}\ncontent-type: {content_type}\ncache: miss\n\n{text}"
        )))
    }
}

/// Search is registered only when explicitly enabled.
pub struct WebSearch;

#[async_trait]
impl Tool for WebSearch {
    fn name(&self) -> &'static str {
        "web_search"
    }

    fn description(&self) -> &'static str {
        "Search the web through the configured provider (duckduckgo, searxng, tavily, brave, \
         exa, or a custom JSON endpoint). Returns titles, URLs, and snippets. Disabled unless \
         [web.search] enabled = true."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "query": {"type": "string", "description": "Search query."},
                "max_results": {
                    "type": "integer", "minimum": 1, "maximum": 20,
                    "description": "Maximum results. Default from config."
                }
            }),
            &["query"],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let config = &ctx.web.search;
        if !config.enabled {
            bail!("web_search is disabled in config ([web.search] enabled = false)");
        }
        let query = required_str(&args, "query")?;
        let limit = optional_u64(&args, "max_results")?
            .unwrap_or(config.max_results as u64)
            .clamp(1, 20) as usize;
        let urls = search(config, query, limit).await?;
        if urls.is_empty() {
            return Ok(ToolOutput::text(format!("No results for '{query}'")));
        }
        let mut output = format!("query: {query}\nprovider: {}\n\n", config.provider);
        for (index, result) in urls.iter().enumerate() {
            output.push_str(&format!(
                "{}. {}\n   {}\n   {}\n",
                index + 1,
                result.title,
                result.url,
                result.snippet
            ));
        }
        Ok(ToolOutput::text(output))
    }
}

struct SearchResult {
    title: String,
    url: String,
    snippet: String,
}

async fn search(config: &WebSearchConfig, query: &str, limit: usize) -> Result<Vec<SearchResult>> {
    let provider = config.provider.trim().to_ascii_lowercase();
    let client = reqwest::Client::builder()
        .user_agent("palicode-web-search/1")
        .timeout(Duration::from_secs(20))
        .build()
        .context("cannot build search client")?;
    match provider.as_str() {
        "duckduckgo" | "ddg" => {
            let response = client
                .get(url_with_query(
                    "https://html.duckduckgo.com/html/",
                    &[("q", query)],
                ))
                .send()
                .await
                .context("DuckDuckGo search failed")?;
            let html = response.text().await?;
            Ok(parse_duckduckgo(&html, limit))
        }
        "searxng" | "searx" => {
            let endpoint = config
                .endpoint
                .as_deref()
                .unwrap_or("https://searx.be/search");
            let response = client
                .get(url_with_query(
                    endpoint,
                    &[("q", query), ("format", "json")],
                ))
                .send()
                .await
                .context("SearXNG search failed")?;
            let json: Value = response.json().await.context("invalid SearXNG JSON")?;
            Ok(parse_json_results(&json, limit))
        }
        "custom" | "json" => {
            let endpoint = config
                .endpoint
                .as_deref()
                .context("web.search.endpoint is required for the custom provider")?;
            let mut request = client.get(url_with_query(endpoint, &[("q", query)]));
            if !config.api_key_env.is_empty()
                && let Ok(key) = std::env::var(&config.api_key_env)
            {
                request = request.bearer_auth(key);
            }
            let response = request.send().await.context("custom search failed")?;
            let json: Value = response.json().await.context("invalid search JSON")?;
            Ok(parse_json_results(&json, limit))
        }
        "tavily" => {
            let key = api_key(config, "TAVILY_API_KEY")?;
            let response = client
                .post("https://api.tavily.com/search")
                .json(&json!({
                    "api_key": key,
                    "query": query,
                    "max_results": limit,
                    "search_depth": "basic",
                }))
                .send()
                .await
                .context("Tavily search failed")?;
            let json: Value = response.json().await.context("invalid Tavily JSON")?;
            let results = json
                .get("results")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .take(limit)
                        .map(|item| SearchResult {
                            title: item
                                .get("title")
                                .and_then(Value::as_str)
                                .unwrap_or("(untitled)")
                                .to_string(),
                            url: item
                                .get("url")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            snippet: item
                                .get("content")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            Ok(results)
        }
        "brave" => {
            let key = api_key(config, "BRAVE_API_KEY")?;
            let response = client
                .get(url_with_query(
                    "https://api.search.brave.com/res/v1/web/search",
                    &[("q", query), ("count", &limit.to_string())],
                ))
                .header("X-Subscription-Token", key)
                .header("Accept", "application/json")
                .send()
                .await
                .context("Brave search failed")?;
            let json: Value = response.json().await.context("invalid Brave JSON")?;
            let results = json
                .get("web")
                .and_then(|web| web.get("results"))
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .take(limit)
                        .map(|item| SearchResult {
                            title: item
                                .get("title")
                                .and_then(Value::as_str)
                                .unwrap_or("(untitled)")
                                .to_string(),
                            url: item
                                .get("url")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            snippet: item
                                .get("description")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            Ok(results)
        }
        "exa" => {
            let key = api_key(config, "EXA_API_KEY")?;
            let response = client
                .post("https://api.exa.ai/search")
                .header("x-api-key", key)
                .json(&json!({
                    "query": query,
                    "numResults": limit,
                    "contents": {"text": {"maxCharacters": 500}},
                }))
                .send()
                .await
                .context("Exa search failed")?;
            let json: Value = response.json().await.context("invalid Exa JSON")?;
            let results = json
                .get("results")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .take(limit)
                        .map(|item| SearchResult {
                            title: item
                                .get("title")
                                .and_then(Value::as_str)
                                .unwrap_or("(untitled)")
                                .to_string(),
                            url: item
                                .get("url")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            snippet: item
                                .get("text")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .chars()
                                .take(300)
                                .collect(),
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            Ok(results)
        }
        other => bail!("unknown web.search.provider '{other}'"),
    }
}

/// Resolve the API key from the configured env var, falling back to the
/// provider's conventional variable name.
fn api_key(config: &WebSearchConfig, fallback: &str) -> Result<String> {
    for variable in [config.api_key_env.as_str(), fallback] {
        if variable.is_empty() {
            continue;
        }
        if let Ok(value) = std::env::var(variable)
            && !value.trim().is_empty()
        {
            return Ok(value);
        }
    }
    bail!(
        "web.search.provider requires an API key in {} (or web.search.api_key_env)",
        fallback
    )
}

fn url_with_query(base: &str, pairs: &[(&str, &str)]) -> String {
    let Ok(mut url) = reqwest::Url::parse(base) else {
        return base.to_string();
    };
    {
        let mut query = url.query_pairs_mut();
        for (key, value) in pairs {
            query.append_pair(key, value);
        }
    }
    url.to_string()
}

fn parse_json_results(json: &Value, limit: usize) -> Vec<SearchResult> {
    let Some(items) = json.get("results").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            Some(SearchResult {
                title: item
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("(untitled)")
                    .to_string(),
                url: item.get("url").and_then(Value::as_str)?.to_string(),
                snippet: item
                    .get("content")
                    .or_else(|| item.get("snippet"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            })
        })
        .take(limit)
        .collect()
}

fn parse_duckduckgo(html: &str, limit: usize) -> Vec<SearchResult> {
    let mut results = Vec::new();
    let mut rest = html;
    while let Some(start) = rest.find("result__a") {
        rest = &rest[start..];
        let Some(href) = rest.find("href=\"") else {
            break;
        };
        let after = &rest[href + 6..];
        let Some(end) = after.find('"') else { break };
        let raw = &after[..end];
        let Some(close) = rest.find("</a>") else {
            break;
        };
        let title = html_to_text(&rest[..close]);
        let url = decode_entities(raw);
        if url.starts_with("http") {
            results.push(SearchResult {
                title: title.trim().to_string(),
                url,
                snippet: String::new(),
            });
        }
        if results.len() >= limit {
            break;
        }
        rest = &rest[close + 4..];
    }
    results
}

fn check_domain(host: &str, config: &WebConfig) -> Result<()> {
    let host = host.to_ascii_lowercase();
    if config
        .denied_domains
        .iter()
        .any(|domain| domain_matches(&host, domain))
    {
        bail!("domain '{host}' is denied by web.denied_domains");
    }
    if !config.allowed_domains.is_empty()
        && !config
            .allowed_domains
            .iter()
            .any(|domain| domain_matches(&host, domain))
    {
        bail!("domain '{host}' is not in web.allowed_domains");
    }
    Ok(())
}

fn domain_matches(host: &str, domain: &str) -> bool {
    let domain = domain.trim().trim_start_matches('.').to_ascii_lowercase();
    host == domain || host.ends_with(&format!(".{domain}"))
}

fn normalize_url(raw: &str) -> Result<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        bail!("url must not be empty");
    }
    if raw.contains("://") && !raw.starts_with("http://") && !raw.starts_with("https://") {
        bail!("only http(s) URLs are supported");
    }
    let with_scheme = if raw.starts_with("http://") || raw.starts_with("https://") {
        raw.to_string()
    } else {
        format!("https://{raw}")
    };
    let url = reqwest::Url::parse(&with_scheme).with_context(|| format!("invalid URL '{raw}'"))?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("only http(s) URLs are supported");
    }
    if url.host_str().is_none() {
        bail!("URL has no host");
    }
    Ok(url.to_string())
}

fn host_of(url: &str) -> Result<String> {
    let url = reqwest::Url::parse(url).with_context(|| format!("invalid URL '{url}'"))?;
    url.host_str()
        .map(|host| host.to_ascii_lowercase())
        .context("URL has no host")
}

fn cache_dir() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("PALICODE_WEB_CACHE") {
        return Some(PathBuf::from(path));
    }
    let base = dirs::cache_dir()?;
    Some(base.join(crate::config::APP_NAME).join("web"))
}

fn cache_path(url: &str) -> Option<PathBuf> {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    url.hash(&mut hasher);
    Some(cache_dir()?.join(format!("{:x}.txt", hasher.finish())))
}

fn read_cache(url: &str, ttl_secs: u64) -> Option<String> {
    if ttl_secs == 0 {
        return None;
    }
    let path = cache_path(url)?;
    let metadata = std::fs::metadata(&path).ok()?;
    let modified = metadata.modified().ok()?;
    let age = SystemTime::now().duration_since(modified).ok()?.as_secs();
    if age > ttl_secs {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

fn write_cache(url: &str, text: &str) -> Result<()> {
    let Some(path) = cache_path(url) else {
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    crate::util::fsio::write_atomic(&path, text.as_bytes())?;
    Ok(())
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max).collect();
        out.push_str("\n... (truncated)");
        out
    }
}

fn collapse_blank_lines(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut blank = 0;
    for line in text.lines() {
        if line.trim().is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
        } else {
            blank = 0;
        }
        output.push_str(line.trim_end());
        output.push('\n');
    }
    output.trim().to_string()
}

/// A deliberately small HTML-to-text converter: strips scripts/styles, treats
/// block tags as line breaks, and decodes the common entities.
pub fn html_to_text(html: &str) -> String {
    let mut cleaned = String::with_capacity(html.len());
    let mut rest = html;
    let mut in_skip = false;
    while let Some(index) = rest.find('<') {
        if !in_skip {
            cleaned.push_str(&rest[..index]);
        }
        let after = &rest[index..];
        let Some(end) = after.find('>') else {
            break;
        };
        let tag = after[1..end].trim().to_ascii_lowercase();
        let name = tag
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_start_matches('/');
        let block = matches!(
            name,
            "p" | "div"
                | "br"
                | "li"
                | "tr"
                | "h1"
                | "h2"
                | "h3"
                | "h4"
                | "h5"
                | "h6"
                | "section"
                | "article"
                | "header"
                | "footer"
                | "pre"
                | "table"
                | "ul"
                | "ol"
                | "blockquote"
        );
        if name == "script" || name == "style" || name == "noscript" || name == "svg" {
            in_skip = !tag.starts_with('/');
        }
        if !in_skip && (block || name == "br") {
            cleaned.push('\n');
        } else if !in_skip {
            cleaned.push(' ');
        }
        rest = &after[end + 1..];
    }
    if !in_skip {
        cleaned.push_str(rest);
    }
    decode_entities(&cleaned)
}

fn decode_entities(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find('&') {
        output.push_str(&rest[..index]);
        let after = &rest[index..];
        let Some(end) = after.find(';').filter(|end| *end <= 10) else {
            output.push('&');
            rest = &after[1..];
            continue;
        };
        let entity = &after[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" | "#39" => Some('\''),
            "nbsp" => Some(' '),
            value if value.starts_with("#x") => u32::from_str_radix(&value[2..], 16)
                .ok()
                .and_then(char::from_u32),
            value if value.starts_with('#') => {
                value[1..].parse::<u32>().ok().and_then(char::from_u32)
            }
            _ => None,
        };
        match decoded {
            Some(ch) => output.push(ch),
            None => output.push_str(&after[..=end]),
        }
        rest = &after[end + 1..];
    }
    output.push_str(rest);
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ToolsConfig, WebConfig};
    use std::path::Path;
    use tempfile::tempdir;

    fn context(root: &Path) -> ToolContext {
        ToolContext::from_config(root, &ToolsConfig::default()).unwrap()
    }

    #[test]
    fn html_becomes_readable_text() {
        let html = "<html><head><style>x{}</style></head><body><h1>Hello</h1><p>A &amp; B</p><script>bad()</script></body></html>";
        let text = html_to_text(html);
        assert!(text.contains("Hello"));
        assert!(text.contains("A & B"));
        assert!(!text.contains("bad"));
        assert!(!text.contains("x{}"));
    }

    #[test]
    fn domain_rules_respect_deny_and_allow() {
        let mut config = WebConfig {
            denied_domains: vec!["evil.example".to_string()],
            ..WebConfig::default()
        };
        assert!(check_domain("evil.example", &config).is_err());
        assert!(check_domain("sub.evil.example", &config).is_err());
        assert!(check_domain("good.example", &config).is_ok());
        config.allowed_domains = vec!["good.example".to_string()];
        assert!(check_domain("other.example", &config).is_err());
        assert!(check_domain("docs.good.example", &config).is_ok());
    }

    #[test]
    fn normalizes_urls() {
        assert_eq!(
            normalize_url("example.com").unwrap(),
            "https://example.com/"
        );
        assert!(normalize_url("file:///etc/passwd").is_err());
    }

    #[tokio::test]
    async fn fetch_is_disabled_by_config() {
        let dir = tempdir().unwrap();
        let mut ctx = context(dir.path());
        ctx.web.enabled = false;
        let error = WebFetch
            .execute(json!({"url": "https://example.com"}), &ctx)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("disabled"));
    }

    #[test]
    fn parses_json_search_results() {
        let json = json!({"results": [{"title": "T", "url": "https://a", "content": "C"}]});
        let results = parse_json_results(&json, 5);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].url, "https://a");
    }

    #[test]
    fn api_key_reports_missing_environment() {
        let config = WebSearchConfig {
            api_key_env: String::new(),
            ..Default::default()
        };
        let error = api_key(&config, "PALICODE_TEST_DEFINITELY_UNSET_KEY").unwrap_err();
        assert!(error.to_string().contains("API key"), "got: {error}");
    }
}
