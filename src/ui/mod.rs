//! ratatui application: panes, overlays, and the agent worker.

pub mod agents;
pub mod app;
pub mod chat;
pub mod diff;
pub mod markdown;
pub mod math;
pub mod motion;
pub mod plan;
pub mod theme;
pub mod tool_line;
pub mod util;
pub mod worker;

use crate::agent::AgentSession;
use crate::config::Config;
use crate::provider;
use crate::state::{SESSION_ACTIVE, SessionRecord, StateStore, now_epoch};
use crate::tools::{ToolContext, ToolRegistry};
use crate::ui::app::Bootstrap;
use crate::ui::chat::ChatState;
use anyhow::{Context, Result, bail};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use std::io::{Stdout, stdout};
use tokio::sync::mpsc;

pub async fn run(
    config: Config,
    config_path: std::path::PathBuf,
    mut ctx: ToolContext,
    provider_name: Option<String>,
    model: Option<String>,
    resume_id: Option<String>,
    agent: Option<String>,
) -> Result<()> {
    crate::trace::mark("startup:enter");
    let (command_tx, command_rx) = mpsc::unbounded_channel::<worker::AgentCommand>();
    let (ui_tx, ui_rx) = mpsc::unbounded_channel::<worker::UiMessage>();
    let (progress_tx, mut progress_rx) = mpsc::unbounded_channel::<crate::tools::ToolProgress>();
    ctx.progress_tx = Some(progress_tx);
    let progress_ui = ui_tx.clone();
    tokio::spawn(async move {
        while let Some(progress) = progress_rx.recv().await {
            let _ = progress_ui.send(worker::UiMessage::ToolProgress {
                id: progress.tool_id,
                tail: progress.tail,
            });
        }
    });

    // Paint first: resolve the configured model without a network round trip.
    // Unknown/expired providers fall back to the blocking resolver so OAuth
    // refresh and model discovery still work.
    let (resolved, fast) =
        match provider::resolve_fast(&config, provider_name.as_deref(), model.as_deref()) {
            Ok(resolved) => (resolved, true),
            Err(err) => {
                crate::trace::mark("startup:provider_fallback");
                let resolved =
                    provider::resolve(&config, provider_name.as_deref(), model.as_deref())
                        .await
                        .with_context(|| format!("{err:#}"))?;
                (resolved, false)
            }
        };
    crate::trace::mark("startup:provider");
    let provider = resolved.provider.name().to_string();
    let model = resolved.model;

    let store = match StateStore::open() {
        Ok(store) => Some(store),
        Err(err) => {
            eprintln!("warning: durable state disabled: {err:#}");
            None
        }
    };
    crate::trace::mark("startup:state");
    let bootstrap = build_bootstrap_quick(
        store.as_ref(),
        resume_id.as_deref(),
        &ctx,
        &provider,
        &model,
    )?;
    crate::trace::mark("startup:sessions");
    let session_id = bootstrap.session_id.clone();
    let recovered = bootstrap.recovered.clone();

    let registry = ToolRegistry::for_config_at(&config, &ctx.cwd);
    let mut session = AgentSession::new(
        resolved.provider,
        model.clone(),
        registry,
        ctx.clone(),
        &config,
    );

    let interrupt = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    session.set_interrupt_token(interrupt.clone());
    let mouse = config.tui.mouse;
    let worker = worker::spawn(
        session,
        config.clone(),
        store.clone(),
        session_id.clone(),
        command_rx,
        ui_tx.clone(),
    );
    let shutdown = command_tx.clone();
    let mut app = app::App::new(
        config.clone(),
        config_path,
        ctx.clone(),
        provider.clone(),
        model.clone(),
        store.clone(),
        bootstrap,
        command_tx.clone(),
        ui_rx,
    );
    app.set_pending_hydration(store.is_some());
    app.set_connecting(fast);
    app.set_interrupt_token(interrupt);
    if let Some(agent) = agent {
        let _ = command_tx.send(worker::AgentCommand::SetAgent(agent));
    }

    // Opening the terminal before the database read means first paint never
    // waits on session history.
    let mut guard = TerminalGuard::enter(mouse)?;
    app.set_keyboard_enhanced(guard.keyboard_enhanced);

    spawn_hydration(
        store.clone(),
        session_id,
        recovered,
        ui_tx.clone(),
        command_tx.clone(),
    );
    spawn_provider_probe(config.clone(), provider, model, ui_tx.clone());
    spawn_mention_index(ctx.cwd.clone(), ui_tx.clone());
    spawn_semantic_index(config.semantic.clone(), ctx.cwd.clone());

    crate::trace::mark("startup:first_paint_pending");
    let result = app.run(&mut guard.terminal).await;
    app.shutdown();
    crate::trace::mark("shutdown:ui");
    drop(guard);
    let _ = shutdown.send(worker::AgentCommand::Shutdown);
    if tokio::time::timeout(std::time::Duration::from_secs(2), worker)
        .await
        .is_err()
    {
        // The worker is stuck in a provider call or hook; the process is exiting.
    }
    crate::trace::report();
    result
}

/// Load persisted history off the UI thread and hand it to both the app and
/// the agent worker.
fn spawn_hydration(
    store: Option<StateStore>,
    session_id: String,
    recovered: Option<String>,
    ui: mpsc::UnboundedSender<worker::UiMessage>,
    commands: mpsc::UnboundedSender<worker::AgentCommand>,
) {
    let Some(store) = store else {
        let _ = ui.send(worker::UiMessage::Hydrated {
            messages: Vec::new(),
            plan: None,
            recovered,
        });
        return;
    };
    tokio::task::spawn_blocking(move || {
        let messages = store.load_messages(&session_id).unwrap_or_default();
        let plan = store.load_plan(&session_id).ok().flatten();
        crate::trace::mark("startup:hydrated");
        let _ = commands.send(worker::AgentCommand::Hydrate(messages.clone()));
        let _ = ui.send(worker::UiMessage::Hydrated {
            messages,
            plan,
            recovered,
        });
    });
}

/// Warm the model picker and surface connection problems without blocking the
/// first frame.
fn spawn_provider_probe(
    config: Config,
    provider: String,
    model: String,
    ui: mpsc::UnboundedSender<worker::UiMessage>,
) {
    tokio::spawn(async move {
        let probes = provider::probe_all(&config).await;
        let groups = probes
            .into_iter()
            .map(|probe| {
                let (models, error) = match probe.result {
                    Ok(models) => (models, None),
                    Err(error) => (Vec::new(), Some(error)),
                };
                worker::ModelGroup {
                    provider: probe.name,
                    models,
                    error,
                    has_credentials: probe.has_credentials,
                }
            })
            .collect();
        crate::trace::mark("startup:models_probed");
        let _ = ui.send(worker::UiMessage::ModelsLoaded {
            provider,
            model,
            groups,
        });
    });
}

/// Rebuild the `@` index in the background and publish it when ready.
fn spawn_semantic_index(cfg: crate::config::SemanticConfig, cwd: std::path::PathBuf) {
    if !cfg.enabled {
        return;
    }
    tokio::spawn(async move {
        match crate::context::semantic::index(&cwd, &cfg).await {
            Ok(stats) => {
                crate::trace::mark("startup:semantic_indexed");
                tracing::debug!(
                    files = stats.files,
                    chunks = stats.chunks,
                    embedded = stats.embedded,
                    "semantic index refreshed"
                );
            }
            Err(err) => {
                tracing::debug!(error = %err, "semantic index failed");
            }
        }
    });
}

fn spawn_mention_index(cwd: std::path::PathBuf, ui: mpsc::UnboundedSender<worker::UiMessage>) {
    tokio::spawn(async move {
        let files =
            tokio::task::spawn_blocking(move || crate::context::mention::load_or_build(&cwd))
                .await
                .unwrap_or_default();
        crate::trace::mark("startup:mentions");
        let _ = ui.send(worker::UiMessage::MentionsLoaded(files));
    });
}

#[allow(dead_code)]
pub(crate) fn build_bootstrap(
    store: Option<&StateStore>,
    resume_id: Option<&str>,
    ctx: &ToolContext,
    provider: &str,
    model: &str,
) -> Result<Bootstrap> {
    let mut bootstrap = build_bootstrap_quick(store, resume_id, ctx, provider, model)?;
    if let Some(store) = store {
        hydrate_bootstrap(&mut bootstrap, store)?;
    }
    Ok(bootstrap)
}

fn build_bootstrap_quick(
    store: Option<&StateStore>,
    resume_id: Option<&str>,
    ctx: &ToolContext,
    provider: &str,
    model: &str,
) -> Result<Bootstrap> {
    let Some(store) = store else {
        if let Some(id) = resume_id {
            bail!("durable state is unavailable; cannot resume session '{id}'");
        }
        return Ok(Bootstrap::default());
    };

    let cwd = ctx.cwd.display().to_string();
    let interrupted = store
        .mark_active_interrupted_for_cwd(&cwd)
        .unwrap_or_default();
    let mut sessions = store.list_sessions_for_cwd(&cwd)?;
    let chosen = if let Some(id) = resume_id {
        let session = store
            .get_session(id)?
            .ok_or_else(|| anyhow::anyhow!("unknown session id '{id}'"))?;
        if session.cwd != cwd {
            bail!(
                "session '{id}' belongs to project '{}', not the current project '{}'",
                session.cwd,
                cwd
            );
        }
        session
    } else if let Some(session) = interrupted.first().cloned() {
        session
    } else if let Some(session) = sessions.first().cloned() {
        session
    } else {
        let now = now_epoch();
        let session = SessionRecord {
            id: uuid::Uuid::new_v4().to_string(),
            title: "New session".to_string(),
            provider: provider.to_string(),
            model: model.to_string(),
            cwd: ctx.cwd.display().to_string(),
            status: SESSION_ACTIVE.to_string(),
            turns: 0,
            created_at: now,
            updated_at: now,
        };
        store.insert_session(&session)?;
        sessions.push(session.clone());
        session
    };
    store.set_active_session(&chosen.id)?;

    let recovered = interrupted
        .iter()
        .any(|session| session.id == chosen.id)
        .then(|| chosen.title.clone());

    Ok(Bootstrap {
        session_id: chosen.id,
        sessions,
        messages: Vec::new(),
        chat: ChatState::new(),
        tools: Vec::new(),
        plan: None,
        recovered,
    })
}

#[allow(dead_code)]
fn hydrate_bootstrap(bootstrap: &mut Bootstrap, store: &StateStore) -> Result<()> {
    let messages = store.load_messages(&bootstrap.session_id)?;
    let plan = store.load_plan(&bootstrap.session_id)?;
    let (chat, tools) = ChatState::restore(&messages);
    bootstrap.messages = messages;
    bootstrap.chat = chat;
    bootstrap.tools = tools;
    bootstrap.plan = plan;
    Ok(())
}

pub(crate) struct TerminalGuard {
    pub(crate) terminal: Terminal<CrosstermBackend<Stdout>>,
    pub(crate) keyboard_enhanced: bool,
}

/// Terminals known to implement the kitty keyboard protocol. We avoid probing
/// because crossterm's query can block for two seconds on unsupported terms.
fn supports_keyboard_protocol() -> bool {
    if std::env::var_os("KITTY_WINDOW_ID").is_some() {
        return true;
    }
    if std::env::var("TERM_PROGRAM").is_ok_and(|value| {
        matches!(
            value.to_ascii_lowercase().as_str(),
            "wezterm" | "ghostty" | "kitty" | "alacritty"
        )
    }) {
        return true;
    }
    std::env::var("TERM").is_ok_and(|value| {
        let value = value.to_ascii_lowercase();
        value.contains("kitty")
            || value.contains("foot")
            || value.contains("ghostty")
            || value.contains("alacritty")
            || value.contains("wezterm")
    })
}

impl TerminalGuard {
    pub(crate) fn enter(mouse: bool) -> Result<Self> {
        enable_raw_mode().context("cannot enable raw mode")?;
        let mut out = stdout();
        let entered = if mouse {
            execute!(
                out,
                EnterAlternateScreen,
                EnableBracketedPaste,
                EnableMouseCapture
            )
        } else {
            execute!(out, EnterAlternateScreen, EnableBracketedPaste)
        };
        if let Err(err) = entered {
            let _ = disable_raw_mode();
            return Err(err).context("cannot enter alternate screen");
        }

        // Shift+Enter is only distinguishable with the kitty protocol. Push it
        // where support is likely; the pop on exit restores terminal state.
        let keyboard_enhanced = if supports_keyboard_protocol() {
            execute!(
                out,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )
            .is_ok()
        } else {
            false
        };

        let original_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = disable_raw_mode();
            let _ = execute!(
                std::io::stdout(),
                PopKeyboardEnhancementFlags,
                LeaveAlternateScreen,
                crossterm::cursor::Show
            );
            original_hook(info);
        }));

        let backend = CrosstermBackend::new(out);
        let terminal = match Terminal::new(backend) {
            Ok(terminal) => terminal,
            Err(err) => {
                let _ = disable_raw_mode();
                let _ = execute!(
                    std::io::stdout(),
                    PopKeyboardEnhancementFlags,
                    DisableMouseCapture,
                    DisableBracketedPaste,
                    LeaveAlternateScreen,
                    crossterm::cursor::Show
                );
                return Err(err).context("cannot create terminal");
            }
        };
        Ok(Self {
            terminal,
            keyboard_enhanced,
        })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            std::io::stdout(),
            PopKeyboardEnhancementFlags,
            DisableMouseCapture,
            DisableBracketedPaste,
            LeaveAlternateScreen,
            crossterm::cursor::Show
        );
        let _ = self.terminal.show_cursor();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::state::{SessionRecord, now_epoch};
    use crate::tools::ToolContext;
    use tempfile::tempdir;

    #[test]
    fn bootstrap_recovers_an_interrupted_session() {
        let dir = tempdir().unwrap();
        let store = StateStore::open_at(&dir.path().join("state.db")).unwrap();
        let now = now_epoch();
        let id = "interrupted-1".to_string();
        store
            .insert_session(&SessionRecord {
                id: id.clone(),
                title: "Recover me".to_string(),
                provider: "ollama".to_string(),
                model: "qwen3.5:9b".to_string(),
                cwd: dir.path().display().to_string(),
                status: "active".to_string(),
                turns: 1,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
        store
            .save_checkpoint(
                &id,
                &[
                    crate::provider::Message::system("sys"),
                    crate::provider::Message::user("remember BANANA"),
                    crate::provider::Message::assistant(Some("OK".to_string()), Vec::new()),
                ],
                "turn_end",
            )
            .unwrap();

        let config = Config::default();
        let ctx = ToolContext::from_config(dir.path(), &config.tools).unwrap();
        let bootstrap = build_bootstrap(Some(&store), None, &ctx, "ollama", "qwen3.5:9b").unwrap();
        assert_eq!(bootstrap.session_id, id);
        assert_eq!(bootstrap.recovered.as_deref(), Some("Recover me"));
        assert_eq!(bootstrap.messages.len(), 3);
        assert!(bootstrap.chat.items.iter().any(|item| matches!(
            item,
            crate::ui::chat::ChatItem::User(text) if text.contains("BANANA")
        )));
        assert_eq!(
            store.get_session(&id).unwrap().unwrap().status,
            crate::state::SESSION_ACTIVE
        );
    }

    #[test]
    fn sessions_do_not_leak_between_projects() {
        let one = tempdir().unwrap();
        let two = tempdir().unwrap();
        let store = StateStore::open_at(&one.path().join("state.db")).unwrap();
        let now = now_epoch();
        let mut first = SessionRecord {
            id: "one-session".to_string(),
            title: "One".to_string(),
            provider: "ollama".to_string(),
            model: "qwen3.5:9b".to_string(),
            cwd: one.path().display().to_string(),
            status: "active".to_string(),
            turns: 0,
            created_at: now,
            updated_at: now,
        };
        store.insert_session(&first).unwrap();
        let mut second = first.clone();
        second.id = "two-session".to_string();
        second.cwd = two.path().display().to_string();
        store.insert_session(&second).unwrap();
        first.status = "interrupted".to_string();
        store.insert_session(&first).unwrap();

        let config = Config::default();
        let ctx = ToolContext::from_config(one.path(), &config.tools).unwrap();
        let bootstrap = build_bootstrap(Some(&store), None, &ctx, "ollama", "qwen3.5:9b").unwrap();
        assert_eq!(bootstrap.session_id, "one-session");
        assert!(
            bootstrap
                .sessions
                .iter()
                .all(|session| session.id != "two-session")
        );

        let err = build_bootstrap(
            Some(&store),
            Some("two-session"),
            &ctx,
            "ollama",
            "qwen3.5:9b",
        )
        .unwrap_err();
        assert!(err.to_string().contains("belongs to project"));
    }

    #[test]
    fn unknown_resume_id_is_rejected() {
        let dir = tempdir().unwrap();
        let store = StateStore::open_at(&dir.path().join("state.db")).unwrap();
        let config = Config::default();
        let ctx = ToolContext::from_config(dir.path(), &config.tools).unwrap();
        let err = build_bootstrap(
            Some(&store),
            Some("does-not-exist"),
            &ctx,
            "ollama",
            "qwen3.5:9b",
        )
        .unwrap_err();
        assert!(err.to_string().contains("unknown session"));
    }
}
