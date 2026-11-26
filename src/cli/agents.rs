//! `palicode agents` — list primary and subagent definitions.

use crate::config::Config;
use anyhow::Result;
use serde::Serialize;
use std::path::Path;

#[derive(Serialize)]
struct AgentRow<'a> {
    name: &'a str,
    mode: &'static str,
    description: &'a str,
    source: &'static str,
    tools: &'a [String],
    deny: &'a [String],
    model: Option<&'a str>,
    write_allow: &'a [String],
}

pub fn run(config: &Config, cwd: &Path, json: bool) -> Result<()> {
    let registry = crate::agents::AgentRegistry::load(cwd, config.project_trusted);
    if !registry.warnings.is_empty() {
        for warning in &registry.warnings {
            eprintln!("warning: {warning}");
        }
    }
    if json {
        let rows: Vec<AgentRow<'_>> = registry
            .primary_agents()
            .into_iter()
            .chain(registry.subagents())
            .map(|agent| AgentRow {
                name: &agent.name,
                mode: agent.mode.label(),
                description: &agent.description,
                source: match agent.source {
                    crate::agents::AgentSource::BuiltIn => "built-in",
                    crate::agents::AgentSource::Project => "project",
                    crate::agents::AgentSource::Plugin => "plugin",
                    crate::agents::AgentSource::User => "user",
                },
                tools: &agent.tools,
                deny: &agent.deny,
                model: agent.model.as_deref(),
                write_allow: &agent.write_allow,
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    for agent in registry.primary_agents() {
        println!(
            "{:<12} primary   {:<10} {}",
            agent.name,
            match agent.source {
                crate::agents::AgentSource::BuiltIn => "built-in",
                crate::agents::AgentSource::Project => "project",
                crate::agents::AgentSource::Plugin => "plugin",
                crate::agents::AgentSource::User => "user",
            },
            agent.description
        );
    }
    for agent in registry.subagents() {
        println!(
            "{:<12} subagent  {:<10} {}",
            agent.name,
            match agent.source {
                crate::agents::AgentSource::BuiltIn => "built-in",
                crate::agents::AgentSource::Project => "project",
                crate::agents::AgentSource::Plugin => "plugin",
                crate::agents::AgentSource::User => "user",
            },
            agent.description
        );
    }
    Ok(())
}
