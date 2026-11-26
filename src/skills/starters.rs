//! Built-in starter skill pack.
//!
//! The SKILL.md files live in `skills/starters/` and are embedded so
//! `palicode skill install <name>` works from any directory.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

pub struct Starter {
    pub name: &'static str,
    pub skill: &'static str,
    pub tests: &'static str,
}

macro_rules! starter {
    ($name:literal) => {
        Starter {
            name: $name,
            skill: include_str!(concat!("../../skills/starters/", $name, "/SKILL.md")),
            tests: include_str!(concat!("../../skills/starters/", $name, "/tests.toml")),
        }
    };
}

pub const STARTERS: &[Starter] = &[
    starter!("changelog"),
    starter!("ci-fix"),
    starter!("commit"),
    starter!("kubernetes-review"),
    starter!("onboard"),
    starter!("openapi-review"),
    starter!("perf-profile"),
    starter!("pr-describe"),
    starter!("refactor"),
    starter!("review"),
    starter!("security-audit"),
    starter!("tdd"),
    starter!("terraform-review"),
    starter!("test-gaps"),
    starter!("upgrade-deps"),
];

pub fn find(name: &str) -> Option<&'static Starter> {
    STARTERS.iter().find(|starter| starter.name == name)
}

pub fn install(base: &Path, starter: &Starter) -> Result<PathBuf> {
    let dir = base.join(starter.name);
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    std::fs::write(dir.join("SKILL.md"), starter.skill)?;
    std::fs::write(dir.join("tests.toml"), starter.tests)?;
    Ok(dir)
}

pub fn install_all(base: &Path) -> Result<Vec<PathBuf>> {
    STARTERS
        .iter()
        .map(|starter| install(base, starter))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn every_starter_is_a_valid_v2_skill() {
        assert_eq!(STARTERS.len(), 15);
        let dir = tempdir().unwrap();
        install_all(dir.path()).unwrap();
        let registry = crate::skills::SkillRegistry::load_from_dir(dir.path());
        assert!(registry.warnings.is_empty(), "{:?}", registry.warnings);
        assert_eq!(registry.list().count(), 15);
        for skill in registry.list() {
            assert_eq!(skill.version, 2, "{}", skill.name);
            assert!(!skill.tests.is_empty(), "{} has no tests", skill.name);
            assert!(
                !skill.success_criteria.is_empty(),
                "{} has no success criteria",
                skill.name
            );
        }
    }
}
