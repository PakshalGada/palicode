//! `palicode doctor`: inspect configuration, state, providers, sandbox, hooks.

use crate::config::Config;
use crate::tools::sandbox;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Pass,
    Warn,
    Fail,
}

impl Level {
    fn label(self) -> &'static str {
        match self {
            Level::Pass => "PASS",
            Level::Warn => "WARN",
            Level::Fail => "FAIL",
        }
    }
}

pub async fn run(config: &Config, config_path: &Path, cwd: &Path, offline: bool) -> i32 {
    let mut failures = 0;
    let mut check = |level: Level, name: &str, detail: String| {
        if level == Level::Fail {
            failures += 1;
        }
        println!("{:<4} {:<18} {detail}", level.label(), name);
    };

    if config_path.is_file() {
        check(Level::Pass, "config", format!("{}", config_path.display()));
    } else {
        check(
            Level::Warn,
            "config",
            format!(
                "{} not found; built-in defaults are used",
                config_path.display()
            ),
        );
    }
    check(
        Level::Pass,
        "workspace",
        format!(
            "{} ({})",
            cwd.display(),
            if config.project_trusted {
                "trusted"
            } else {
                "UNTRUSTED — run `palicode trust`"
            }
        ),
    );
    if !config.project_trusted {
        check(
            Level::Warn,
            "trust",
            "project config/rules/commands/skills are ignored".to_string(),
        );
    }
    if config.managed.active {
        if let Some(error) = &config.managed.error {
            check(Level::Fail, "managed policy", error.clone());
        } else {
            check(
                Level::Pass,
                "managed policy",
                format!(
                    "{} (bypass={} persistent-approvals={})",
                    config
                        .managed
                        .path
                        .as_ref()
                        .map(|path| path.display().to_string())
                        .unwrap_or_else(|| "(unknown path)".to_string()),
                    if config.managed.disable_bypass_permissions {
                        "disabled"
                    } else {
                        "allowed"
                    },
                    if config.managed.disable_always_approve {
                        "disabled"
                    } else {
                        "allowed"
                    }
                ),
            );
        }
    } else {
        check(Level::Pass, "managed policy", "inactive".to_string());
    }

    match crate::state::StateStore::open() {
        Ok(store) => check(Level::Pass, "state", format!("{}", store.path().display())),
        Err(err) => check(Level::Fail, "state", format!("{err:#}")),
    }

    let shell_ok = command_available(&config.tools.shell);
    check(
        if shell_ok { Level::Pass } else { Level::Fail },
        "shell",
        config.tools.shell.to_string(),
    );
    if config.tools.path_sandbox {
        let root = config.tools.sandbox_root.as_deref().unwrap_or(cwd);
        let cwd_canonical = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        let ok = root
            .canonicalize()
            .map(|root| cwd_canonical.starts_with(&root))
            .unwrap_or(false);
        check(
            if ok { Level::Pass } else { Level::Fail },
            "path sandbox",
            format!("root={} cwd={}", root.display(), cwd.display()),
        );
    }

    if config.sandbox.enabled {
        let available = sandbox::backend_available(&config.sandbox);
        check(
            if available { Level::Pass } else { Level::Fail },
            "os sandbox",
            format!(
                "backend={} installed={available} network={}",
                config.sandbox.backend, config.sandbox.allow_network
            ),
        );
        if config.sandbox.allow_network && !config.sandbox.network_allowlist.is_empty() {
            check(
                Level::Warn,
                "network rules",
                "network_allowlist is advisory; backends currently allow/deny all network"
                    .to_string(),
            );
        }
        #[cfg(windows)]
        check(
            Level::Warn,
            "os sandbox",
            "Windows Job Objects isolate the process tree; file/network isolation requires WSL"
                .to_string(),
        );
    } else {
        check(Level::Pass, "os sandbox", "disabled".to_string());
    }

    check(
        Level::Pass,
        "hooks",
        format!(
            "{} rule(s), enabled={}",
            config.hooks.rules.len(),
            config.hooks.enabled
        ),
    );
    if !config.hooks.rules.is_empty() && !command_available(&config.tools.shell) {
        check(
            Level::Fail,
            "hook shell",
            "hook shell is not available".to_string(),
        );
    }

    for provider in &config.providers.list {
        if !provider.enabled {
            continue;
        }
        if !provider.has_credentials() {
            check(
                Level::Warn,
                "provider",
                format!("{}: no API key", provider.name),
            );
        }
    }

    if offline {
        check(
            Level::Pass,
            "providers",
            "reachability check skipped (--offline)".to_string(),
        );
    } else {
        let probes = crate::provider::probe_all(config).await;
        for probe in probes {
            if !probe.enabled {
                continue;
            }
            match &probe.result {
                Ok(models) => check(
                    Level::Pass,
                    "provider",
                    format!("{}: {} model(s)", probe.name, models.len()),
                ),
                Err(err) => check(Level::Warn, "provider", format!("{}: {err}", probe.name)),
            }
        }
    }

    if failures == 0 {
        println!("\nDoctor: OK");
        0
    } else {
        println!("\nDoctor: {failures} failure(s)");
        1
    }
}

fn command_available(program: &str) -> bool {
    if Path::new(program).is_file() {
        return true;
    }
    #[cfg(windows)]
    let status = std::process::Command::new("where").arg(program).status();
    #[cfg(not(windows))]
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!(
            "command -v {} >/dev/null 2>&1",
            program.replace('\'', "'\\''")
        ))
        .status();
    status.map(|status| status.success()).unwrap_or(false)
}
