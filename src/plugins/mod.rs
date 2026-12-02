//! Project plugins: JSON-RPC tool servers declared in
//! `.palicode/plugins/*.toml` (or `*/plugin.toml`).
//!
//! A manifest declares the command and the tool schemas it exposes. Tools are
//! registered as `plugin__<plugin>__<tool>` so normal permission rules and
//! per-tool timeouts apply. Connections are lazy and shared.

use crate::config::{HookRule, HooksConfig};
use crate::tools::{Tool, ToolContext, ToolOutput};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

const DEFAULT_TIMEOUT_SECS: u64 = 30;

#[derive(Debug, Clone, Deserialize)]
pub struct PluginManifest {
    /// 1 = legacy content/tool plugin, 2 = packaged plugin with host API.
    #[serde(default = "default_api_version")]
    pub api_version: u32,
    pub plugin: PluginMeta,
}

fn default_api_version() -> u32 {
    1
}

#[derive(Debug, Clone, Deserialize)]
pub struct PluginMeta {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Package version. Required for `api_version = 2`.
    #[serde(default)]
    pub version: String,
    /// Host capability grants: `fs:read`, `fs:write`, `http:fetch`,
    /// `process:run`, `store`, `session:read`.
    #[serde(default)]
    pub permissions: Vec<String>,
    /// Minimal compatibility constraints, e.g. `palicode = ">=0.7"`.
    #[serde(default)]
    pub engines: BTreeMap<String, String>,
    /// JSON-RPC tool server command. Optional for content-only plugins.
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub tools: Vec<PluginToolSpec>,
    /// Directories or files (relative to the plugin) contributing commands.
    #[serde(default)]
    pub commands: Vec<String>,
    /// Directories or `SKILL.md` files contributing skills.
    #[serde(default)]
    pub skills: Vec<String>,
    /// Directories or `.md` files contributing agents.
    #[serde(default)]
    pub agents: Vec<String>,
    /// Inline hook rules.
    #[serde(default)]
    pub hooks: Vec<HookRule>,
    /// TOML files containing hook rules (`[[hooks.rules]]` or `[[hooks]]`).
    #[serde(default)]
    pub hook_files: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PluginToolSpec {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub input_schema: Option<Value>,
    /// Tools are treated as mutating unless explicitly marked read-only.
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

fn default_timeout() -> u64 {
    DEFAULT_TIMEOUT_SECS
}

impl PluginToolSpec {
    fn schema(&self) -> Value {
        self.input_schema.clone().unwrap_or_else(
            || json!({"type": "object", "properties": {}, "additionalProperties": true}),
        )
    }
}

#[derive(Debug, Clone)]
pub struct LoadedPlugin {
    pub path: PathBuf,
    pub manifest: PluginManifest,
}

#[derive(Default)]
pub struct PluginRegistry {
    plugins: Vec<LoadedPlugin>,
    cwd: PathBuf,
}

impl PluginRegistry {
    pub fn load(cwd: &Path, trusted: bool) -> Self {
        if !trusted {
            return Self::default();
        }
        let disabled: HashSet<String> = read_lock(cwd)
            .map(|lock| {
                lock.plugins
                    .into_iter()
                    .filter(|(_, record)| !record.enabled)
                    .map(|(name, _)| name)
                    .collect()
            })
            .unwrap_or_default();
        let directory = cwd.join(".palicode").join("plugins");
        let mut plugins = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&directory) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with('.'))
                {
                    continue;
                }
                let manifest_path =
                    if path.is_file() && path.extension().is_some_and(|ext| ext == "toml") {
                        Some(path)
                    } else if path.is_dir() && path.join("plugin.toml").is_file() {
                        Some(path.join("plugin.toml"))
                    } else {
                        None
                    };
                let Some(manifest_path) = manifest_path else {
                    continue;
                };
                match load_manifest(&manifest_path) {
                    Ok(manifest) if disabled.contains(&manifest.plugin.name) => {}
                    Ok(manifest) => plugins.push(LoadedPlugin {
                        path: manifest_path,
                        manifest,
                    }),
                    Err(err) => {
                        tracing::warn!(path = %manifest_path.display(), error = %err, "ignoring invalid plugin");
                    }
                }
            }
        }
        plugins.sort_by(|left, right| left.manifest.plugin.name.cmp(&right.manifest.plugin.name));
        Self {
            plugins,
            cwd: cwd.to_path_buf(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }

    pub fn plugins(&self) -> &[LoadedPlugin] {
        &self.plugins
    }

    pub fn command_paths(&self) -> Vec<PathBuf> {
        self.paths(|plugin| &plugin.manifest.plugin.commands)
    }

    pub fn skill_paths(&self) -> Vec<PathBuf> {
        self.paths(|plugin| &plugin.manifest.plugin.skills)
    }

    pub fn agent_paths(&self) -> Vec<PathBuf> {
        self.paths(|plugin| &plugin.manifest.plugin.agents)
    }

    /// Hook rules declared inline or in plugin hook files.
    pub fn hook_rules(&self) -> Vec<HookRule> {
        let mut rules = Vec::new();
        for plugin in &self.plugins {
            rules.extend(plugin.manifest.plugin.hooks.clone());
            for entry in &plugin.manifest.plugin.hook_files {
                let Some(path) = resolve_entry(plugin_dir(plugin), entry) else {
                    continue;
                };
                match parse_hook_file(&path) {
                    Ok(mut parsed) => rules.append(&mut parsed),
                    Err(err) => tracing::warn!(
                        plugin = %plugin.manifest.plugin.name,
                        path = %path.display(),
                        error = %err,
                        "ignoring invalid plugin hook file"
                    ),
                }
            }
        }
        rules
    }

    fn paths(&self, entries: impl Fn(&LoadedPlugin) -> &Vec<String>) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        for plugin in &self.plugins {
            let dir = plugin_dir(plugin);
            for entry in entries(plugin) {
                if let Some(path) = resolve_entry(dir, entry) {
                    paths.push(path);
                } else {
                    tracing::warn!(
                        plugin = %plugin.manifest.plugin.name,
                        entry = %entry,
                        "ignoring missing or escaping plugin path"
                    );
                }
            }
        }
        paths
    }

    pub fn runtimes(&self) -> Vec<Arc<PluginRuntime>> {
        self.plugins
            .iter()
            .filter(|plugin| {
                !plugin.manifest.plugin.command.trim().is_empty()
                    && !plugin.manifest.plugin.name.trim().is_empty()
            })
            .map(|plugin| {
                Arc::new(PluginRuntime::new(
                    plugin.manifest.plugin.clone(),
                    self.cwd.clone(),
                ))
            })
            .collect()
    }
}

fn plugin_dir(plugin: &LoadedPlugin) -> &Path {
    plugin.path.parent().unwrap_or_else(|| Path::new("."))
}

fn resolve_entry(plugin_dir: &Path, entry: &str) -> Option<PathBuf> {
    let entry = entry.trim();
    if entry.is_empty() {
        return None;
    }
    let relative = Path::new(entry);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return None;
    }
    let path = plugin_dir.join(relative);
    path.exists().then_some(path)
}

#[derive(Debug, Default, Deserialize)]
struct PluginHookFile {
    #[serde(default)]
    hooks: Vec<HookRule>,
    #[serde(default)]
    rules: Vec<HookRule>,
}

fn parse_hook_file(path: &Path) -> Result<Vec<HookRule>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read hook file {}", path.display()))?;
    if let Ok(config) = toml::from_str::<HooksConfig>(&text)
        && !config.rules.is_empty()
    {
        return Ok(config.rules);
    }
    let file = toml::from_str::<PluginHookFile>(&text)
        .with_context(|| format!("invalid hook file {}", path.display()))?;
    if !file.hooks.is_empty() {
        return Ok(file.hooks);
    }
    if !file.rules.is_empty() {
        return Ok(file.rules);
    }
    bail!("hook file {} declares no hooks", path.display())
}

fn load_manifest(path: &Path) -> Result<PluginManifest> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let manifest: PluginManifest = toml::from_str(&text)
        .with_context(|| format!("invalid plugin manifest {}", path.display()))?;
    if !matches!(manifest.api_version, 1 | 2) {
        bail!(
            "unsupported plugin api_version {} (expected 1 or 2)",
            manifest.api_version
        );
    }
    if manifest.plugin.name.trim().is_empty() {
        bail!("plugin.name must not be empty");
    }
    if manifest.api_version >= 2 && manifest.plugin.version.trim().is_empty() {
        bail!("api_version = 2 plugins must declare plugin.version");
    }
    if let Some(requirement) = manifest.plugin.engines.get("palicode")
        && !engine_allows(requirement)
    {
        bail!(
            "plugin requires palicode {requirement}, but this build is {}",
            env!("CARGO_PKG_VERSION")
        );
    }
    let known_permissions = [
        "fs:read",
        "fs:write",
        "http:fetch",
        "process:run",
        "store",
        "session:read",
        "*",
    ];
    for permission in &manifest.plugin.permissions {
        if !known_permissions.contains(&permission.as_str()) {
            bail!("unknown plugin permission '{permission}'");
        }
    }
    let mut tool_names = HashSet::new();
    for tool in &manifest.plugin.tools {
        if tool.name.trim().is_empty() {
            bail!("plugin tool name must not be empty");
        }
        if !tool_names.insert(tool.name.clone()) {
            bail!("duplicate plugin tool '{}'", tool.name);
        }
        if let Some(schema) = &tool.input_schema
            && schema.get("type").and_then(Value::as_str) != Some("object")
        {
            bail!("plugin tool '{}' schema must be an object type", tool.name);
        }
    }
    if !manifest.plugin.tools.is_empty() && manifest.plugin.command.trim().is_empty() {
        bail!("plugin.command is required when the plugin declares tools");
    }
    if manifest.plugin.tools.is_empty()
        && manifest.plugin.command.trim().is_empty()
        && manifest.plugin.commands.is_empty()
        && manifest.plugin.skills.is_empty()
        && manifest.plugin.agents.is_empty()
        && manifest.plugin.hooks.is_empty()
        && manifest.plugin.hook_files.is_empty()
    {
        bail!("plugin declares no tools, commands, skills, agents, or hooks");
    }
    Ok(manifest)
}

fn engine_allows(requirement: &str) -> bool {
    let requirement = requirement.trim();
    let (operator, version) = [
        (">=", requirement.strip_prefix(">=")),
        ("<=", requirement.strip_prefix("<=")),
        (">", requirement.strip_prefix('>')),
        ("<", requirement.strip_prefix('<')),
        ("=", requirement.strip_prefix('=')),
        ("^", requirement.strip_prefix('^')),
        ("~", requirement.strip_prefix('~')),
    ]
    .into_iter()
    .find_map(|(operator, value)| value.map(|value| (operator, value.trim())))
    .unwrap_or(("=", requirement));
    let Some(current) = parse_semver(env!("CARGO_PKG_VERSION")) else {
        return false;
    };
    let Some(target) = parse_semver(version) else {
        return false;
    };
    match operator {
        ">=" => current >= target,
        ">" => current > target,
        "<=" => current <= target,
        "<" => current < target,
        "^" => current >= target && current.0 == target.0,
        "~" => current >= target && current.0 == target.0 && current.1 == target.1,
        _ => current == target,
    }
}

fn parse_semver(value: &str) -> Option<(u64, u64, u64)> {
    let value = value.trim().trim_start_matches('v');
    let mut parts = value.split('.');
    Some((
        parts.next()?.parse().ok()?,
        parts.next().unwrap_or("0").parse().ok()?,
        parts
            .next()
            .unwrap_or("0")
            .split(['-', '+'])
            .next()
            .unwrap_or("0")
            .parse()
            .ok()?,
    ))
}

#[derive(Debug, Clone)]
pub struct HostContext {
    pub cwd: PathBuf,
    pub data_dir: PathBuf,
    pub permissions: Vec<String>,
    pub session_id: String,
    pub model: String,
}

impl HostContext {
    fn allows(&self, permission: &str) -> bool {
        self.permissions
            .iter()
            .any(|granted| granted == permission || granted == "*")
    }
}

pub struct PluginRuntime {
    manifest: PluginMeta,
    cwd: PathBuf,
    process: Mutex<Option<PluginProcess>>,
}

impl PluginRuntime {
    fn new(manifest: PluginMeta, cwd: PathBuf) -> Self {
        Self {
            manifest,
            cwd,
            process: Mutex::new(None),
        }
    }

    pub fn name(&self) -> &str {
        &self.manifest.name
    }

    pub fn tools(&self) -> &[PluginToolSpec] {
        &self.manifest.tools
    }

    fn host_context(&self, ctx: &ToolContext) -> HostContext {
        let base = dirs::data_local_dir()
            .unwrap_or_else(|| self.cwd.join(".palicode"))
            .join(crate::config::APP_NAME)
            .join("plugin-data")
            .join(&self.manifest.name);
        let _ = std::fs::create_dir_all(&base);
        HostContext {
            cwd: self.cwd.clone(),
            data_dir: base,
            permissions: self.manifest.permissions.clone(),
            session_id: ctx.session_id.clone(),
            model: ctx.model.clone(),
        }
    }

    async fn call(&self, tool: &str, arguments: Value, host: &HostContext) -> Result<String> {
        let mut guard = self.process.lock().await;
        if guard.is_none() {
            *guard = Some(PluginProcess::start(&self.manifest, &self.cwd, host).await?);
        }
        let process = guard.as_mut().context("plugin process disappeared")?;
        let result = process.call(tool, arguments, host).await;
        if result.is_err() {
            *guard = None;
        }
        result
    }
}

struct PluginProcess {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    timeout: Duration,
}

impl PluginProcess {
    async fn start(manifest: &PluginMeta, cwd: &Path, host: &HostContext) -> Result<Self> {
        let mut command = Command::new(&manifest.command);
        command
            .args(&manifest.args)
            .envs(&manifest.env)
            .env("PALICODE_PLUGIN_ROOT", cwd)
            .env("PALICODE_PLUGIN_DATA", &host.data_dir)
            .current_dir(cwd)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let mut child = command.spawn().with_context(|| {
            format!(
                "cannot start plugin '{}' ({})",
                manifest.name, manifest.command
            )
        })?;
        let stdin = child.stdin.take().context("plugin has no stdin")?;
        let stdout = child.stdout.take().context("plugin has no stdout")?;
        let mut process = Self {
            _child: child,
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 1,
            timeout: Duration::from_secs(manifest.timeout_secs.clamp(1, 600)),
        };
        process
            .request(
                "initialize",
                json!({
                    "client": "palicode",
                    "version": env!("CARGO_PKG_VERSION"),
                    "api_version": 2,
                    "permissions": manifest.permissions,
                    "plugin_data": host.data_dir.display().to_string(),
                }),
                host,
            )
            .await
            .with_context(|| format!("plugin '{}' failed to initialize", manifest.name))?;
        Ok(process)
    }

    async fn send(&mut self, message: &Value) -> Result<()> {
        let body = serde_json::to_vec(message)?;
        self.stdin
            .write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes())
            .await?;
        self.stdin.write_all(&body).await?;
        self.stdin.flush().await?;
        Ok(())
    }

    async fn request(&mut self, method: &str, params: Value, host: &HostContext) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .await?;
        let deadline = tokio::time::Instant::now() + self.timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                bail!("plugin timed out during {method}");
            }
            let message = tokio::time::timeout(remaining, read_message(&mut self.stdout))
                .await
                .with_context(|| format!("plugin timed out during {method}"))??
                .with_context(|| format!("plugin closed during {method}"))?;
            if let Some(request_method) = message.get("method").and_then(Value::as_str)
                && let Some(request_id) = message.get("id").cloned()
            {
                let params = message.get("params").cloned().unwrap_or(Value::Null);
                let response = match handle_host_request(host, request_method, params).await {
                    Ok(result) => json!({"jsonrpc": "2.0", "id": request_id, "result": result}),
                    Err(err) => json!({
                        "jsonrpc": "2.0",
                        "id": request_id,
                        "error": {"code": -32603, "message": format!("{err:#}")}
                    }),
                };
                self.send(&response).await?;
                continue;
            }
            if message.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = message.get("error") {
                let text = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error");
                bail!("plugin rejected {method}: {text}");
            }
            return Ok(message.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    async fn call(&mut self, tool: &str, arguments: Value, host: &HostContext) -> Result<String> {
        let result = self
            .request(
                "tools/call",
                json!({"name": tool, "arguments": arguments}),
                host,
            )
            .await?;
        Ok(render_result(&result))
    }
}

async fn handle_host_request(host: &HostContext, method: &str, params: Value) -> Result<Value> {
    match method {
        "fs/read" => {
            require_permission(host, "fs:read")?;
            let path = host_path(host, &params)?;
            let bytes =
                std::fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
            let body = String::from_utf8_lossy(&bytes[..bytes.len().min(1_048_576)]).to_string();
            Ok(json!({"path": path.display().to_string(), "content": body, "bytes": bytes.len()}))
        }
        "fs/write" => {
            require_permission(host, "fs:write")?;
            let path = host_path(host, &params)?;
            let content = params
                .get("content")
                .and_then(Value::as_str)
                .context("fs/write requires `content`")?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, content)
                .with_context(|| format!("cannot write {}", path.display()))?;
            Ok(json!({"path": path.display().to_string(), "bytes": content.len()}))
        }
        "fs/list" => {
            require_permission(host, "fs:read")?;
            let path = host_path(host, &params)?;
            let mut entries: Vec<Value> = Vec::new();
            for entry in std::fs::read_dir(&path)? {
                let entry = entry?;
                entries.push(json!({
                    "name": entry.file_name().to_string_lossy(),
                    "is_dir": entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false),
                }));
            }
            entries.sort_by_key(|entry| entry["name"].as_str().unwrap_or("").to_string());
            Ok(json!({"path": path.display().to_string(), "entries": entries}))
        }
        "fs/stat" => {
            require_permission(host, "fs:read")?;
            let path = host_path(host, &params)?;
            let metadata = std::fs::metadata(&path)?;
            Ok(json!({
                "path": path.display().to_string(),
                "is_dir": metadata.is_dir(),
                "is_file": metadata.is_file(),
                "len": metadata.len(),
                "modified_ms": metadata.modified().ok().and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok()).map(|duration| duration.as_millis() as u64),
            }))
        }
        "http/fetch" => {
            require_permission(host, "http:fetch")?;
            let url = params
                .get("url")
                .and_then(Value::as_str)
                .context("http/fetch requires `url`")?;
            let method = params
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("GET")
                .to_ascii_uppercase();
            let client = reqwest::Client::new();
            let mut request = client.request(reqwest::Method::from_bytes(method.as_bytes())?, url);
            if let Some(headers) = params.get("headers").and_then(Value::as_object) {
                for (key, value) in headers {
                    if let Some(value) = value.as_str() {
                        request = request.header(key, value);
                    }
                }
            }
            if let Some(body) = params.get("body").and_then(Value::as_str) {
                request = request.body(body.to_string());
            }
            let response = request.timeout(Duration::from_secs(30)).send().await?;
            let status = response.status().as_u16();
            let body = response.text().await?;
            Ok(json!({
                "status": status,
                "body": crate::util::text::truncate_middle(&body, 1_048_576),
            }))
        }
        "process/run" => {
            require_permission(host, "process:run")?;
            let command = params
                .get("command")
                .and_then(Value::as_str)
                .context("process/run requires `command`")?;
            let cwd = params
                .get("cwd")
                .and_then(Value::as_str)
                .map(|cwd| host_path(host, &json!({"path": cwd})))
                .transpose()?
                .unwrap_or_else(|| host.cwd.clone());
            let mut process = tokio::process::Command::new(command);
            if let Some(args) = params.get("args").and_then(Value::as_array) {
                process.args(args.iter().filter_map(Value::as_str));
            }
            process
                .current_dir(cwd)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true);
            let timeout = params
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .unwrap_or(30_000)
                .clamp(100, 600_000);
            let output = tokio::time::timeout(Duration::from_millis(timeout), process.output())
                .await
                .context("process/run timed out")??;
            Ok(json!({
                "status": output.status.code(),
                "stdout": crate::util::text::truncate_middle(&String::from_utf8_lossy(&output.stdout), 1_048_576),
                "stderr": crate::util::text::truncate_middle(&String::from_utf8_lossy(&output.stderr), 1_048_576),
            }))
        }
        "store/get" | "store/set" | "store/delete" => {
            require_permission(host, "store")?;
            let key = params
                .get("key")
                .and_then(Value::as_str)
                .context("store methods require `key`")?;
            let path = host.data_dir.join("store.json");
            let mut store = std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .and_then(|value| value.as_object().cloned())
                .unwrap_or_default();
            match method {
                "store/get" => Ok(store.get(key).cloned().unwrap_or(Value::Null)),
                "store/set" => {
                    store.insert(
                        key.to_string(),
                        params.get("value").cloned().unwrap_or(Value::Null),
                    );
                    std::fs::write(&path, serde_json::to_vec_pretty(&store)?)?;
                    Ok(json!({"ok": true}))
                }
                _ => {
                    store.remove(key);
                    std::fs::write(&path, serde_json::to_vec_pretty(&store)?)?;
                    Ok(json!({"ok": true}))
                }
            }
        }
        "session/info" => {
            require_permission(host, "session:read")?;
            Ok(json!({
                "session_id": host.session_id,
                "cwd": host.cwd.display().to_string(),
                "model": host.model,
                "plugin_data": host.data_dir.display().to_string(),
            }))
        }
        "session/messages" => {
            require_permission(host, "session:read")?;
            Ok(json!({"messages": []}))
        }
        other => bail!("unsupported host method '{other}'"),
    }
}

fn require_permission(host: &HostContext, permission: &str) -> Result<()> {
    if host.allows(permission) {
        Ok(())
    } else {
        bail!("plugin did not request the '{permission}' capability")
    }
}

fn host_path(host: &HostContext, params: &Value) -> Result<PathBuf> {
    let raw = params.get("path").and_then(Value::as_str).unwrap_or(".");
    crate::util::path::resolve_path_with_roots(
        &host.cwd,
        Some(&host.cwd),
        std::slice::from_ref(&host.data_dir),
        raw,
    )
}

fn render_result(result: &Value) -> String {
    match result {
        Value::String(text) => text.clone(),
        Value::Null => "(no output)".to_string(),
        Value::Object(object) => {
            if let Some(text) = object.get("content").and_then(Value::as_str) {
                return text.to_string();
            }
            if let Some(items) = object.get("content").and_then(Value::as_array) {
                let text = items
                    .iter()
                    .filter_map(|item| item.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n");
                if !text.is_empty() {
                    return text;
                }
            }
            serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string())
        }
        other => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
    }
}

async fn read_message<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R) -> Result<Option<Value>> {
    let mut length = None;
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line).await?;
        if read == 0 {
            return Ok(None);
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some(value) = trimmed.strip_prefix("Content-Length:") {
            length = value.trim().parse::<usize>().ok();
        }
    }
    let Some(length) = length else {
        bail!("plugin sent a message without Content-Length");
    };
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).await?;
    let value = serde_json::from_slice(&body).context("invalid JSON from plugin")?;
    Ok(Some(value))
}

pub struct PluginTool {
    name: &'static str,
    description: &'static str,
    spec: PluginToolSpec,
    runtime: Arc<PluginRuntime>,
}

impl PluginTool {
    pub fn new(runtime: Arc<PluginRuntime>, spec: PluginToolSpec) -> Self {
        let name: &'static str =
            Box::leak(format!("plugin__{}__{}", runtime.name(), spec.name).into_boxed_str());
        let description: &'static str = Box::leak(spec.description.clone().into_boxed_str());
        Self {
            name,
            description,
            spec,
            runtime,
        }
    }
}

#[async_trait]
impl Tool for PluginTool {
    fn name(&self) -> &'static str {
        self.name
    }

    fn description(&self) -> &'static str {
        self.description
    }

    fn schema(&self) -> Value {
        self.spec.schema()
    }

    fn read_only(&self) -> bool {
        self.spec.read_only
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let timeout = Duration::from_secs(
            self.spec
                .timeout_secs
                .unwrap_or(self.runtime.manifest.timeout_secs)
                .clamp(1, 600),
        );
        let host = self.runtime.host_context(ctx);
        let output = tokio::time::timeout(timeout, self.runtime.call(&self.spec.name, args, &host))
            .await
            .with_context(|| {
                format!(
                    "plugin tool '{}' timed out after {}s",
                    self.name,
                    timeout.as_secs()
                )
            })??;
        Ok(ToolOutput::text(output))
    }
}

/// List plugin manifests for `palicode plugin list`.
pub fn list(cwd: &Path) -> Vec<LoadedPlugin> {
    PluginRegistry::load(cwd, true).plugins
}

/// Hook rules contributed by trusted project plugins.
pub fn hook_rules(cwd: &Path, trusted: bool) -> Vec<HookRule> {
    PluginRegistry::load(cwd, trusted).hook_rules()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstallRecord {
    pub name: String,
    pub source: String,
    pub target: String,
    pub installed_at: i64,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub checksum: String,
    #[serde(default)]
    pub api_version: u32,
    #[serde(default)]
    pub permissions: Vec<String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

fn default_enabled() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct InstallLock {
    #[serde(default)]
    plugins: BTreeMap<String, InstallRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarketplaceEntry {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub source: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct MarketplaceIndex {
    #[serde(default)]
    plugins: Vec<MarketplaceEntry>,
}

const INSTALL_LOCK: &str = ".installed.toml";

/// Install a manifest file, a directory containing `plugin.toml`, or a git
/// repository into `.palicode/plugins/`.
pub fn install(cwd: &Path, source: &str, name: Option<&str>) -> Result<PathBuf> {
    let plugins = cwd.join(".palicode").join("plugins");
    std::fs::create_dir_all(&plugins)
        .with_context(|| format!("cannot create {}", plugins.display()))?;
    let source_path = Path::new(source);
    let source_record = if source_path.exists() {
        source_path
            .canonicalize()
            .unwrap_or_else(|_| source_path.to_path_buf())
            .display()
            .to_string()
    } else {
        source.to_string()
    };

    let (target, manifest_path) = if source_path.is_file() {
        let file_name = match name {
            Some(name) => format!("{}.toml", validate_name(name)?),
            None => source_path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .context("cannot determine manifest file name")?,
        };
        let target = plugins.join(file_name);
        if target.exists() {
            remove_path(&target)?;
        }
        std::fs::copy(source_path, &target)
            .with_context(|| format!("cannot copy {}", source_path.display()))?;
        let manifest = target.clone();
        (target, manifest)
    } else {
        let target_name = name
            .map(|name| validate_name(name).map(str::to_string))
            .transpose()?
            .or_else(|| {
                source_path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| "plugin".to_string());
        let target = plugins.join(&target_name);
        if target.exists() {
            remove_path(&target)?;
        }
        if source_path.is_dir() {
            copy_dir(source_path, &target)?;
        } else if is_git_source(source) {
            let status = std::process::Command::new("git")
                .args(["clone", "--depth", "1", source])
                .arg(&target)
                .status()
                .context("cannot run git clone")?;
            if !status.success() {
                bail!("git clone failed for {source}");
            }
        } else {
            bail!("source must be a TOML manifest, a directory, or a git URL");
        }
        let manifest = target.join("plugin.toml");
        if !manifest.is_file() {
            bail!("installed plugin has no plugin.toml");
        }
        (target, manifest)
    };

    let manifest = load_manifest(&manifest_path)?;
    let checksum = manifest_checksum(&manifest_path)?;
    let mut lock = read_lock(cwd)?;
    lock.plugins.insert(
        manifest.plugin.name.clone(),
        InstallRecord {
            name: manifest.plugin.name.clone(),
            source: source_record,
            target: target.display().to_string(),
            installed_at: now_epoch(),
            version: manifest.plugin.version.clone(),
            checksum,
            api_version: manifest.api_version,
            permissions: manifest.plugin.permissions.clone(),
            enabled: true,
        },
    );
    write_lock(cwd, &lock)?;
    Ok(target)
}

fn manifest_checksum(path: &Path) -> Result<String> {
    let bytes =
        std::fs::read(path).with_context(|| format!("cannot checksum {}", path.display()))?;
    let digest = Sha256::digest(&bytes);
    Ok(format!("sha256:{digest:x}"))
}

/// Enable or disable a palicode-managed plugin without uninstalling it.
pub fn set_enabled(cwd: &Path, name: &str, enabled: bool) -> Result<()> {
    let name = validate_name(name)?;
    let mut lock = read_lock(cwd)?;
    let record = lock
        .plugins
        .get_mut(name)
        .with_context(|| format!("plugin '{name}' was not installed by palicode"))?;
    record.enabled = enabled;
    write_lock(cwd, &lock)?;
    Ok(())
}

/// Validate one manifest or plugin directory. Returns human-readable warnings
/// for optional issues and an error for fatal ones.
pub fn validate_path(path: &Path) -> Result<Vec<String>> {
    let manifest_path = if path.is_dir() {
        path.join("plugin.toml")
    } else {
        path.to_path_buf()
    };
    let manifest = load_manifest(&manifest_path)?;
    let mut warnings = Vec::new();
    if manifest.api_version == 1 {
        warnings.push("legacy plugin: set api_version = 2 to use the host API".to_string());
    }
    if manifest.plugin.version.trim().is_empty() {
        warnings.push("plugin.version is empty".to_string());
    }
    if manifest
        .plugin
        .permissions
        .iter()
        .any(|p| p == "process:run")
    {
        warnings.push("process:run lets the plugin execute commands in the workspace".to_string());
    }
    if manifest.plugin.permissions.iter().any(|p| p == "fs:write") {
        warnings.push("fs:write lets the plugin modify workspace files".to_string());
    }
    Ok(warnings)
}

/// Start a plugin and complete the initialize handshake without calling a tool.
pub async fn test_plugin(cwd: &Path, name: &str) -> Result<()> {
    let name = validate_name(name)?;
    let record = read_lock(cwd)?
        .plugins
        .get(name)
        .cloned()
        .with_context(|| format!("plugin '{name}' was not installed by palicode"))?;
    let target = PathBuf::from(&record.target);
    let manifest_path = if target.is_dir() {
        target.join("plugin.toml")
    } else {
        target.clone()
    };
    let manifest = load_manifest(&manifest_path)?;
    if manifest.plugin.command.trim().is_empty() {
        return Ok(());
    }
    let data_dir = dirs::data_local_dir()
        .unwrap_or_else(|| cwd.join(".palicode"))
        .join(crate::config::APP_NAME)
        .join("plugin-data")
        .join(&manifest.plugin.name);
    std::fs::create_dir_all(&data_dir)?;
    let host = HostContext {
        cwd: cwd.to_path_buf(),
        data_dir,
        permissions: manifest.plugin.permissions.clone(),
        session_id: "plugin-test".to_string(),
        model: "test".to_string(),
    };
    let _ = PluginProcess::start(&manifest.plugin, cwd, &host).await?;
    Ok(())
}

/// Install a plugin from the configured marketplace by name.
pub fn install_from_marketplace(
    cwd: &Path,
    marketplace_name: &str,
    install_name: Option<&str>,
) -> Result<PathBuf> {
    let entry = marketplace_find(cwd, marketplace_name)
        .with_context(|| format!("marketplace has no plugin '{marketplace_name}'"))?;
    install(cwd, &entry.source, install_name.or(Some(&entry.name)))
}

pub fn update(cwd: &Path, name: Option<&str>, source: Option<&str>) -> Result<Vec<PathBuf>> {
    if source.is_some() && name.is_none() {
        bail!("--source requires a plugin name for `plugin update`");
    }
    let lock = read_lock(cwd)?;
    let names: Vec<String> = match name {
        Some(name) => vec![validate_name(name)?.to_string()],
        None => lock.plugins.keys().cloned().collect(),
    };
    if names.is_empty() {
        bail!("no plugins installed by palicode; install one first");
    }
    let mut updated = Vec::new();
    for name in names {
        let record = lock
            .plugins
            .get(&name)
            .with_context(|| format!("plugin '{name}' was not installed by palicode"))?;
        let source = source
            .map(str::to_string)
            .unwrap_or_else(|| record.source.clone());
        updated.push(install(cwd, &source, Some(&name))?);
    }
    Ok(updated)
}

pub fn remove(cwd: &Path, name: &str) -> Result<PathBuf> {
    let name = validate_name(name)?;
    let mut lock = read_lock(cwd)?;
    let target = lock
        .plugins
        .remove(name)
        .map(|record| PathBuf::from(record.target))
        .or_else(|| find_installed_path(cwd, name));
    let Some(target) = target else {
        bail!("plugin '{name}' is not installed");
    };
    let root = cwd.join(".palicode").join("plugins");
    if !target.starts_with(&root) {
        bail!(
            "refusing to remove {} because it is outside {}",
            target.display(),
            root.display()
        );
    }
    remove_path(&target)?;
    write_lock(cwd, &lock)?;
    Ok(target)
}

pub fn installed(cwd: &Path) -> Vec<InstallRecord> {
    read_lock(cwd)
        .map(|lock| lock.plugins.into_values().collect())
        .unwrap_or_default()
}

pub fn marketplace_entries(cwd: &Path) -> Vec<MarketplaceEntry> {
    let mut entries: BTreeMap<String, MarketplaceEntry> = BTreeMap::new();
    for path in marketplace_paths(cwd) {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let index: MarketplaceIndex = match toml::from_str(&text) {
            Ok(index) => index,
            Err(err) => {
                tracing::warn!(path = %path.display(), error = %err, "ignoring invalid marketplace index");
                continue;
            }
        };
        for entry in index.plugins {
            entries.insert(entry.name.clone(), entry);
        }
    }
    entries.into_values().collect()
}

pub fn marketplace_find(cwd: &Path, name: &str) -> Option<MarketplaceEntry> {
    marketplace_entries(cwd)
        .into_iter()
        .find(|entry| entry.name == name)
}

pub fn marketplace_search(cwd: &Path, query: &str) -> Vec<MarketplaceEntry> {
    let query = query.trim().to_ascii_lowercase();
    marketplace_entries(cwd)
        .into_iter()
        .filter(|entry| {
            query.is_empty()
                || entry.name.to_ascii_lowercase().contains(&query)
                || entry.description.to_ascii_lowercase().contains(&query)
        })
        .collect()
}

fn marketplace_paths(cwd: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(path) = std::env::var_os("PALICODE_MARKETPLACE")
        && !path.is_empty()
    {
        paths.push(PathBuf::from(path));
    }
    if let Some(base) = dirs::config_dir() {
        paths.push(base.join(crate::config::APP_NAME).join("marketplace.toml"));
    }
    paths.push(cwd.join(".palicode").join("marketplace.toml"));
    paths
}

fn read_lock(cwd: &Path) -> Result<InstallLock> {
    let path = cwd.join(".palicode").join("plugins").join(INSTALL_LOCK);
    if !path.is_file() {
        return Ok(InstallLock::default());
    }
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("cannot read {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("invalid {}", path.display()))
}

fn write_lock(cwd: &Path, lock: &InstallLock) -> Result<()> {
    let directory = cwd.join(".palicode").join("plugins");
    std::fs::create_dir_all(&directory)
        .with_context(|| format!("cannot create {}", directory.display()))?;
    let path = directory.join(INSTALL_LOCK);
    let text = toml::to_string_pretty(lock).context("cannot serialize plugin install lock")?;
    let temp = path.with_extension("tmp");
    std::fs::write(&temp, text).with_context(|| format!("cannot write {}", temp.display()))?;
    std::fs::rename(&temp, &path).with_context(|| format!("cannot replace {}", path.display()))?;
    Ok(())
}

fn find_installed_path(cwd: &Path, name: &str) -> Option<PathBuf> {
    let plugins = cwd.join(".palicode").join("plugins");
    let directory = plugins.join(name);
    if directory.exists() {
        return Some(directory);
    }
    let manifest = plugins.join(format!("{name}.toml"));
    manifest.exists().then_some(manifest)
}

fn validate_name(name: &str) -> Result<&str> {
    let name = name.trim();
    if name.is_empty() || name.contains('/') || name.contains('\\') || name == "." || name == ".." {
        bail!("invalid plugin name '{name}'");
    }
    Ok(name)
}

fn is_git_source(source: &str) -> bool {
    source.starts_with("http://")
        || source.starts_with("https://")
        || source.starts_with("git@")
        || source.starts_with("ssh://")
        || source.ends_with(".git")
}

fn remove_path(path: &Path) -> Result<()> {
    if path.is_dir() {
        std::fs::remove_dir_all(path)
            .with_context(|| format!("cannot remove {}", path.display()))?;
    } else if path.exists() {
        std::fs::remove_file(path).with_context(|| format!("cannot remove {}", path.display()))?;
    }
    Ok(())
}

fn now_epoch() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn copy_dir(source: &Path, target: &Path) -> Result<()> {
    std::fs::create_dir_all(target)
        .with_context(|| format!("cannot create {}", target.display()))?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        if entry.file_name() == ".git" {
            continue;
        }
        let path = entry.path();
        let destination = target.join(entry.file_name());
        if path.is_dir() {
            copy_dir(&path, &destination)?;
        } else {
            std::fs::copy(&path, &destination)
                .with_context(|| format!("cannot copy {}", path.display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, ToolsConfig};
    use crate::tools::ToolRegistry;
    use tempfile::tempdir;

    fn python_available() -> bool {
        std::process::Command::new("python3")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    const MOCK_PLUGIN: &str = r#"
import sys, json

def send(obj):
    body = json.dumps(obj).encode()
    sys.stdout.buffer.write(b"Content-Length: " + str(len(body)).encode() + b"\r\n\r\n" + body)
    sys.stdout.buffer.flush()

def read():
    length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        line = line.decode().strip()
        if not line:
            break
        if line.lower().startswith("content-length:"):
            length = int(line.split(":", 1)[1])
    return json.loads(sys.stdin.buffer.read(length))

while True:
    message = read()
    if message is None:
        break
    method = message.get("method")
    mid = message.get("id")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {"name": "mock"}})
    elif method == "tools/call":
        args = message.get("params", {}).get("arguments", {})
        text = args.get("text", "")
        send({"jsonrpc": "2.0", "id": mid, "result": {"content": "echo: " + text}})
    else:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "not found"}})
"#;

    #[test]
    fn loads_manifests_only_when_trusted() {
        let dir = tempdir().unwrap();
        let plugins = dir.path().join(".palicode/plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(
            plugins.join("echo.toml"),
            r#"
[plugin]
name = "echo"
command = "python3"
[[plugin.tools]]
name = "echo"
description = "Echo"
read_only = true
[plugin.tools.input_schema]
type = "object"
"#,
        )
        .unwrap();
        assert_eq!(PluginRegistry::load(dir.path(), true).plugins.len(), 1);
        assert!(PluginRegistry::load(dir.path(), false).plugins.is_empty());
    }

    #[test]
    fn loads_commands_skills_agents_and_hooks_from_a_plugin() {
        let dir = tempdir().unwrap();
        let plugin = dir.path().join(".palicode/plugins/kit");
        std::fs::create_dir_all(plugin.join("commands")).unwrap();
        std::fs::create_dir_all(plugin.join("skills/review")).unwrap();
        std::fs::create_dir_all(plugin.join("agents")).unwrap();
        std::fs::write(
            plugin.join("plugin.toml"),
            r#"
[plugin]
name = "kit"
description = "Content-only plugin"
commands = ["commands"]
skills = ["skills"]
agents = ["agents"]
hook_files = ["hooks.toml"]

[[plugin.hooks]]
event = "Stop"
command = "true"
"#,
        )
        .unwrap();
        std::fs::write(
            plugin.join("commands/build.md"),
            "---\ndescription: Build the project\n---\nRun the build.",
        )
        .unwrap();
        std::fs::write(
            plugin.join("skills/review/SKILL.md"),
            "---\ndescription: Review changes\n---\nReview carefully.",
        )
        .unwrap();
        std::fs::write(
            plugin.join("agents/reviewer.md"),
            "---\ndescription: Strict reviewer\n---\nYou review code.",
        )
        .unwrap();
        std::fs::write(
            plugin.join("hooks.toml"),
            r#"
[[hooks]]
event = "Notification"
command = "true"
"#,
        )
        .unwrap();

        let registry = PluginRegistry::load(dir.path(), true);
        assert_eq!(registry.plugins().len(), 1);
        assert_eq!(registry.command_paths().len(), 1);
        assert_eq!(registry.skill_paths().len(), 1);
        assert_eq!(registry.agent_paths().len(), 1);
        assert_eq!(registry.hook_rules().len(), 2);

        let commands = crate::commands::CommandRegistry::load(dir.path(), true);
        let command = commands.get("build").expect("plugin command");
        assert_eq!(command.description, "Build the project");
        assert_eq!(command.source, crate::commands::CommandSource::Plugin);

        let skills = crate::skills::SkillRegistry::load(dir.path(), true);
        let skill = skills.get("review").expect("plugin skill");
        assert_eq!(skill.source, crate::skills::SkillSource::Plugin);

        let agents = crate::agents::AgentRegistry::load(dir.path(), true);
        let agent = agents.get("reviewer").expect("plugin agent");
        assert_eq!(agent.source, crate::agents::AgentSource::Plugin);
    }

    #[test]
    fn installs_updates_and_removes_a_directory_plugin() {
        let project = tempdir().unwrap();
        let source = tempdir().unwrap();
        std::fs::create_dir_all(source.path().join("commands")).unwrap();
        std::fs::write(
            source.path().join("plugin.toml"),
            r#"
[plugin]
name = "kit"
commands = ["commands"]
"#,
        )
        .unwrap();
        std::fs::write(
            source.path().join("commands/build.md"),
            "---\ndescription: Build\n---\nversion one",
        )
        .unwrap();

        let target = install(project.path(), source.path().to_str().unwrap(), Some("kit")).unwrap();
        assert!(target.join("plugin.toml").is_file());
        assert_eq!(
            PluginRegistry::load(project.path(), true).plugins().len(),
            1
        );
        let records = installed(project.path());
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].name, "kit");

        std::fs::write(
            source.path().join("commands/build.md"),
            "---\ndescription: Build\n---\nversion two",
        )
        .unwrap();
        update(project.path(), Some("kit"), None).unwrap();
        let updated = std::fs::read_to_string(target.join("commands/build.md")).unwrap();
        assert!(updated.contains("version two"));

        remove(project.path(), "kit").unwrap();
        assert!(!target.exists());
        assert!(installed(project.path()).is_empty());
    }

    #[test]
    fn installs_from_a_marketplace_index() {
        let project = tempdir().unwrap();
        let source = tempdir().unwrap();
        std::fs::create_dir_all(source.path().join("commands")).unwrap();
        std::fs::write(
            source.path().join("plugin.toml"),
            r#"
[plugin]
name = "kit"
commands = ["commands"]
"#,
        )
        .unwrap();
        std::fs::write(
            source.path().join("commands/build.md"),
            "---\ndescription: Build\n---\nbuild",
        )
        .unwrap();
        let marketplace = project.path().join(".palicode");
        std::fs::create_dir_all(&marketplace).unwrap();
        std::fs::write(
            marketplace.join("marketplace.toml"),
            format!(
                r#"
[[plugins]]
name = "kit"
description = "Content plugin"
version = "0.1.0"
source = "{}"
"#,
                source.path().display()
            ),
        )
        .unwrap();

        let entries = marketplace_search(project.path(), "content");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "kit");
        assert!(marketplace_find(project.path(), "kit").is_some());

        let target = install_from_marketplace(project.path(), "kit", None).unwrap();
        assert!(target.join("commands/build.md").is_file());
        assert_eq!(installed(project.path())[0].name, "kit");
    }

    const HOST_PLUGIN: &str = r#"
import sys, json

def send(obj):
    body = json.dumps(obj).encode()
    sys.stdout.buffer.write(b"Content-Length: " + str(len(body)).encode() + b"\r\n\r\n" + body)
    sys.stdout.buffer.flush()

def read():
    length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        line = line.decode().strip()
        if not line:
            break
        if line.lower().startswith("content-length:"):
            length = int(line.split(":", 1)[1])
    return json.loads(sys.stdin.buffer.read(length))

while True:
    message = read()
    if message is None:
        break
    method = message.get("method")
    mid = message.get("id")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {"name": "host-plugin"}})
    elif method == "tools/call":
        send({"jsonrpc": "2.0", "id": 9001, "method": "fs/read", "params": {"path": "note.txt"}})
        response = read()
        if response and "result" in response:
            content = response["result"].get("content", "")
            send({"jsonrpc": "2.0", "id": mid, "result": {"content": content}})
        else:
            send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32000, "message": "host read failed"}})
    else:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "not found"}})
"#;

    #[test]
    fn validates_v2_manifest_and_permissions() {
        let dir = tempdir().unwrap();
        let manifest = dir.path().join("plugin.toml");
        std::fs::write(
            &manifest,
            r#"
api_version = 2
[plugin]
name = "v2"
version = "1.0.0"
permissions = ["fs:read", "store"]
commands = ["commands"]
"#,
        )
        .unwrap();
        let parsed = load_manifest(&manifest).unwrap();
        assert_eq!(parsed.api_version, 2);
        assert_eq!(parsed.plugin.version, "1.0.0");
        assert!(
            !validate_path(&manifest)
                .unwrap()
                .iter()
                .any(|w| w.contains("legacy"))
        );

        std::fs::write(
            &manifest,
            r#"
api_version = 2
[plugin]
name = "bad"
version = "1.0.0"
permissions = ["root"]
commands = ["commands"]
"#,
        )
        .unwrap();
        assert!(load_manifest(&manifest).is_err());
    }

    #[test]
    fn install_tracks_version_checksum_and_enabled_state() {
        let project = tempdir().unwrap();
        let source = tempdir().unwrap();
        std::fs::create_dir_all(source.path().join("commands")).unwrap();
        std::fs::write(
            source.path().join("plugin.toml"),
            r#"
api_version = 2
[plugin]
name = "kit"
version = "1.2.3"
permissions = ["fs:read"]
commands = ["commands"]
"#,
        )
        .unwrap();
        std::fs::write(
            source.path().join("commands/build.md"),
            "---\ndescription: Build\n---\nbuild",
        )
        .unwrap();

        install(project.path(), source.path().to_str().unwrap(), Some("kit")).unwrap();
        let record = installed(project.path()).remove(0);
        assert_eq!(record.version, "1.2.3");
        assert!(record.checksum.starts_with("sha256:"));
        assert_eq!(record.api_version, 2);
        assert!(record.enabled);
        assert_eq!(
            PluginRegistry::load(project.path(), true).plugins().len(),
            1
        );

        set_enabled(project.path(), "kit", false).unwrap();
        assert!(
            PluginRegistry::load(project.path(), true)
                .plugins()
                .is_empty()
        );
        set_enabled(project.path(), "kit", true).unwrap();
        assert_eq!(
            PluginRegistry::load(project.path(), true).plugins().len(),
            1
        );
    }

    #[tokio::test]
    async fn plugin_can_call_the_host_file_api() {
        if !python_available() {
            return;
        }
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), "host says hello").unwrap();
        let script = dir.path().join("host_plugin.py");
        std::fs::write(&script, HOST_PLUGIN).unwrap();
        let plugins = dir.path().join(".palicode/plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(
            plugins.join("host.toml"),
            format!(
                r#"
api_version = 2
[plugin]
name = "host"
version = "1.0.0"
command = "python3"
args = ["-u", "{}"]
permissions = ["fs:read"]
timeout_secs = 5
[[plugin.tools]]
name = "read_note"
description = "Read a note through the host"
read_only = true
[plugin.tools.input_schema]
type = "object"
"#,
                script.display()
            ),
        )
        .unwrap();
        let config = Config {
            project_trusted: true,
            ..Config::default()
        };
        let registry = ToolRegistry::for_config_at(&config, dir.path());
        let tool = registry.get("plugin__host__read_note").unwrap();
        let ctx =
            crate::tools::ToolContext::from_config(dir.path(), &ToolsConfig::default()).unwrap();
        let output = tool.execute(json!({}), &ctx).await.unwrap();
        assert_eq!(output.content, "host says hello");
    }

    #[tokio::test]
    async fn registers_and_calls_a_plugin_tool() {
        if !python_available() {
            return;
        }
        let dir = tempdir().unwrap();
        let script = dir.path().join("mock_plugin.py");
        std::fs::write(&script, MOCK_PLUGIN).unwrap();
        let plugins = dir.path().join(".palicode/plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(
            plugins.join("echo.toml"),
            format!(
                r#"
[plugin]
name = "echo"
command = "python3"
args = ["-u", "{}"]
timeout_secs = 5
[[plugin.tools]]
name = "echo"
description = "Echo text"
read_only = true
[plugin.tools.input_schema]
type = "object"
properties = {{ text = {{ type = "string" }} }}
required = ["text"]
"#,
                script.display()
            ),
        )
        .unwrap();

        let config = Config {
            project_trusted: true,
            ..Config::default()
        };
        let registry = ToolRegistry::for_config_at(&config, dir.path());
        let tool = registry.get("plugin__echo__echo").unwrap();
        assert!(tool.read_only());
        let ctx =
            crate::tools::ToolContext::from_config(dir.path(), &ToolsConfig::default()).unwrap();
        let output = tool.execute(json!({"text": "hello"}), &ctx).await.unwrap();
        assert_eq!(output.content, "echo: hello");
    }
}
