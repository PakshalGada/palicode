//! `palicode init` — scaffold a project and write a working project config.

use anyhow::{Context, Result};
use clap::ValueEnum;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Template {
    RustCli,
    NextApp,
    PythonApi,
    GoService,
}

pub fn run(
    cwd: &Path,
    template: Option<Template>,
    dir: Option<PathBuf>,
    force: bool,
) -> Result<i32> {
    let target = dir.unwrap_or_else(|| cwd.to_path_buf());
    std::fs::create_dir_all(&target)?;
    let template = match template {
        Some(template) => template,
        None => detect_template(&target).with_context(|| {
            "cannot infer a template for an empty directory; pass --template rust-cli|next-app|python-api|go-service"
        })?,
    };
    let (verify, formatter) = match template {
        Template::RustCli => ("cargo test", Some(("rs", "rustfmt"))),
        Template::NextApp => ("npm run build", None),
        Template::PythonApi => ("python3 -m pytest -q", Some(("py", "ruff format"))),
        Template::GoService => ("go test ./...", Some(("go", "gofmt -w"))),
    };
    match template {
        Template::RustCli => scaffold_rust(&target, force)?,
        Template::NextApp => scaffold_next(&target, force)?,
        Template::PythonApi => scaffold_python(&target, force)?,
        Template::GoService => scaffold_go(&target, force)?,
    }
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("project");
    write_project_config(&target, name, verify, formatter, force)?;
    crate::context::conventions::refresh(&target)?;
    if let Some(starter) = crate::skills::starters::find("review") {
        let skills = target.join(".palicode").join("skills");
        let _ = std::fs::create_dir_all(&skills);
        if force || !skills.join("review").exists() {
            let _ = crate::skills::starters::install(&skills, starter);
        }
    }
    println!(
        "initialized {} with template {:?}",
        target.display(),
        template
    );
    println!("verify command: {verify}");
    println!("next:");
    println!("  palicode trust          # load .palicode/config.toml and skills");
    println!("  palicode index build    # optional symbol map");
    println!("  palicode health         # baseline checks");
    Ok(0)
}

fn detect_template(dir: &Path) -> Option<Template> {
    if dir.join("Cargo.toml").is_file() {
        Some(Template::RustCli)
    } else if dir.join("package.json").is_file() {
        Some(Template::NextApp)
    } else if dir.join("pyproject.toml").is_file() || dir.join("requirements.txt").is_file() {
        Some(Template::PythonApi)
    } else if dir.join("go.mod").is_file() {
        Some(Template::GoService)
    } else {
        None
    }
}

fn write_project_config(
    dir: &Path,
    name: &str,
    verify: &str,
    formatter: Option<(&str, &str)>,
    force: bool,
) -> Result<()> {
    std::fs::create_dir_all(dir.join(".palicode"))?;
    let path = dir.join(".palicode").join("config.toml");
    if path.exists() && !force {
        println!("kept existing {}", path.display());
        return Ok(());
    }
    let mut text = format!(
        "# Project config for {name}\n[general]\nverify_command = \"{verify}\"\nmodel_profile = \"auto\"\n\n"
    );
    if let Some((extension, command)) = formatter {
        text.push_str(&format!(
            "[tools.formatters]\nenabled = true\n\n[[tools.formatters.rules]]\nextensions = [\"{extension}\"]\ncommand = \"{command}\"\n"
        ));
    }
    std::fs::write(&path, text)?;
    Ok(())
}

fn write_file(dir: &Path, relative: &str, content: &str, force: bool) -> Result<()> {
    let path = dir.join(relative);
    if path.exists() && !force {
        println!("kept existing {}", path.display());
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, content).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(())
}

fn scaffold_rust(dir: &Path, force: bool) -> Result<()> {
    let name = dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("app")
        .replace([' ', '-'], "_");
    write_file(
        dir,
        "Cargo.toml",
        &format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\n"
        ),
        force,
    )?;
    write_file(
        dir,
        "src/main.rs",
        "fn main() {\n    println!(\"hello from palicode\");\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn smoke() {\n        assert_eq!(2 + 2, 4);\n    }\n}\n",
        force,
    )?;
    write_file(
        dir,
        "README.md",
        &format!(
            "# {name}\n\n## Build\n\n```bash\ncargo build\n```\n\n## Test\n\n```bash\ncargo test\n```\n"
        ),
        force,
    )?;
    write_file(
        dir,
        "CHANGELOG.md",
        "# Changelog\n\n## Unreleased\n\n- Initial scaffold.\n",
        force,
    )
}

fn scaffold_next(dir: &Path, force: bool) -> Result<()> {
    let name = dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("app")
        .to_ascii_lowercase()
        .replace([' ', '_'], "-");
    write_file(
        dir,
        "package.json",
        &format!(
            "{{\n  \"name\": \"{name}\",\n  \"private\": true,\n  \"scripts\": {{\n    \"dev\": \"next dev\",\n    \"build\": \"next build\",\n    \"lint\": \"next lint\"\n  }},\n  \"dependencies\": {{\n    \"next\": \"^15.0.0\",\n    \"react\": \"^19.0.0\",\n    \"react-dom\": \"^19.0.0\"\n  }}\n}}\n"
        ),
        force,
    )?;
    write_file(
        dir,
        "app/layout.tsx",
        "export default function RootLayout({ children }: { children: React.ReactNode }) {\n  return (<html lang=\"en\"><body>{children}</body></html>);\n}\n",
        force,
    )?;
    write_file(
        dir,
        "app/page.tsx",
        "export default function Page() {\n  return <main><h1>Hello from palicode</h1></main>;\n}\n",
        force,
    )?;
    write_file(
        dir,
        "tsconfig.json",
        "{\n  \"compilerOptions\": {\n    \"target\": \"ES2022\",\n    \"lib\": [\"dom\", \"dom.iterable\", \"esnext\"],\n    \"strict\": true,\n    \"noEmit\": true,\n    \"jsx\": \"preserve\",\n    \"module\": \"esnext\",\n    \"moduleResolution\": \"bundler\",\n    \"plugins\": [{ \"name\": \"next\" }]\n  },\n  \"include\": [\"next-env.d.ts\", \"**/*.ts\", \"**/*.tsx\"]\n}\n",
        force,
    )
}

fn scaffold_python(dir: &Path, force: bool) -> Result<()> {
    write_file(
        dir,
        "pyproject.toml",
        "[project]\nname = \"app\"\nversion = \"0.1.0\"\nrequires-python = \">=3.10\"\n\n[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n",
        force,
    )?;
    write_file(
        dir,
        "app.py",
        "def health() -> dict[str, str]:\n    return {\"status\": \"ok\"}\n",
        force,
    )?;
    write_file(
        dir,
        "tests/test_app.py",
        "from app import health\n\n\ndef test_health():\n    assert health()[\"status\"] == \"ok\"\n",
        force,
    )?;
    write_file(
        dir,
        "README.md",
        "# Python API\n\n```bash\npython3 -m pytest -q\n```\n",
        force,
    )?;
    write_file(
        dir,
        "CHANGELOG.md",
        "# Changelog\n\n## Unreleased\n\n- Initial scaffold.\n",
        force,
    )
}

fn scaffold_go(dir: &Path, force: bool) -> Result<()> {
    write_file(dir, "go.mod", "module example.com/app\n\ngo 1.22\n", force)?;
    write_file(
        dir,
        "main.go",
        "package main\n\nimport \"fmt\"\n\nfunc main() {\n\tfmt.Println(\"hello from palicode\")\n}\n",
        force,
    )?;
    write_file(
        dir,
        "main_test.go",
        "package main\n\nimport \"testing\"\n\nfunc TestSmoke(t *testing.T) {\n\tif 2+2 != 4 {\n\t\tt.Fatal(\"math broke\")\n\t}\n}\n",
        force,
    )?;
    write_file(
        dir,
        "README.md",
        "# Go service\n\n```bash\ngo test ./...\n```\n",
        force,
    )?;
    write_file(
        dir,
        "CHANGELOG.md",
        "# Changelog\n\n## Unreleased\n\n- Initial scaffold.\n",
        force,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn scaffolds_a_rust_project_with_config_and_conventions() {
        let dir = tempdir().unwrap();
        run(dir.path(), Some(Template::RustCli), None, false).unwrap();
        assert!(dir.path().join("Cargo.toml").is_file());
        assert!(dir.path().join("src/main.rs").is_file());
        let config = std::fs::read_to_string(dir.path().join(".palicode/config.toml")).unwrap();
        assert!(config.contains("verify_command = \"cargo test\""));
        assert!(config.contains("rustfmt"));
        assert!(dir.path().join(".palicode/conventions.md").is_file());
        assert!(
            dir.path()
                .join(".palicode/skills/review/SKILL.md")
                .is_file()
        );
    }

    #[test]
    fn detects_an_existing_stack() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("go.mod"), "module example.com/x\n").unwrap();
        assert_eq!(detect_template(dir.path()), Some(Template::GoService));
    }
}
