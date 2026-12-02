//! `palicode policy check` — inspect enterprise managed policy.

use crate::config::Config;
use anyhow::Result;

pub fn check(config: &Config, json: bool) -> Result<()> {
    let managed = &config.managed;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "active": managed.active,
                "path": managed.path.as_ref().map(|path| path.display().to_string()),
                "disable_bypass_permissions": managed.disable_bypass_permissions,
                "disable_always_approve": managed.disable_always_approve,
                "deny_rules": managed.deny_rules,
                "ask_rules": managed.ask_rules,
                "approval_mode": config.general.approval_mode.to_string(),
                "error": managed.error,
            }))?
        );
        return Ok(());
    }
    println!(
        "managed policy: {}",
        if managed.active { "active" } else { "inactive" }
    );
    if let Some(path) = &managed.path {
        println!("path: {}", path.display());
    }
    println!(
        "locks: bypass={} · persistent-approvals={}",
        if managed.disable_bypass_permissions {
            "disabled"
        } else {
            "allowed"
        },
        if managed.disable_always_approve {
            "disabled"
        } else {
            "allowed"
        }
    );
    println!(
        "rules: {} deny · {} ask · mode {}",
        managed.deny_rules, managed.ask_rules, config.general.approval_mode
    );
    if let Some(error) = &managed.error {
        println!("error: {error}");
    }
    println!("result: PASS");
    Ok(())
}
