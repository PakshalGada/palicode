//! REPL and one-shot (`run`) front-ends.

use crate::agent::{AgentEvent, AgentSession};
use crate::approval::NonInteractiveApprover;
use crate::cli::input::{PromptApprover, PromptAsker, SharedInput};
use crate::cli::print::{Mode, Printer};
use crate::cli::{InputFormat, OutputFormat};
use crate::cli::{plan, schema};
use crate::config::{ApprovalMode, Config};
use crate::provider;
use crate::tools::{ToolContext, ToolRegistry};
use anyhow::{Context, Result, bail};
use serde_json::json;
use std::io::{IsTerminal, Write};
use std::sync::Arc;
use tokio::io::AsyncBufReadExt;

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub plan: bool,
    pub output_format: OutputFormat,
    pub input_format: InputFormat,
    pub include_partial_messages: bool,
    pub allowed_tools: Vec<String>,
    pub disallowed_tools: Vec<String>,
    pub tools: Vec<String>,
    pub system_prompt: Option<String>,
    pub append_system_prompt: Option<String>,
    pub max_turns: Option<usize>,
    pub max_budget_usd: Option<f64>,
    pub json_schema: Option<String>,
    pub agent: Option<String>,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            plan: false,
            output_format: OutputFormat::Text,
            input_format: InputFormat::Text,
            include_partial_messages: false,
            allowed_tools: Vec::new(),
            disallowed_tools: Vec::new(),
            tools: Vec::new(),
            system_prompt: None,
            append_system_prompt: None,
            max_turns: None,
            max_budget_usd: None,
            json_schema: None,
            agent: None,
        }
    }
}

enum Emitter {
    Text(Printer),
    Json,
    Stream(StreamWriter),
}

impl Emitter {
    fn event(&mut self, event: AgentEvent) {
        match self {
            Emitter::Text(printer) => printer.event(event),
            Emitter::Json => {}
            Emitter::Stream(writer) => writer.event(event),
        }
    }

    fn finish(&mut self) {
        if let Emitter::Text(printer) = self {
            printer.finish();
        }
    }
}

struct StreamWriter {
    include_partial: bool,
    session_id: String,
}

impl StreamWriter {
    fn emit(&self, value: serde_json::Value) {
        println!("{value}");
        let _ = std::io::stdout().flush();
    }

    fn event(&mut self, event: AgentEvent) {
        let value = match event {
            AgentEvent::TextDelta(text) if self.include_partial => {
                json!({"type":"text_delta","text":text})
            }
            AgentEvent::TextDelta(_) => return,
            AgentEvent::ReasoningDelta(text) if self.include_partial => {
                json!({"type":"reasoning_delta","text":text})
            }
            AgentEvent::ReasoningDelta(_) => return,
            AgentEvent::AssistantMessage => json!({"type":"assistant_message"}),
            AgentEvent::ToolCall {
                id,
                name,
                arguments,
            } => json!({"type":"tool_call","id":id,"name":name,"arguments":arguments}),
            AgentEvent::ToolResult {
                id,
                name,
                output,
                is_error,
                duration_ms,
                metadata,
            } => json!({
                "type":"tool_result","id":id,"name":name,"is_error":is_error,
                "duration_ms":duration_ms,
                "metadata": metadata,
                "output":crate::util::text::truncate_middle(&output, 20_000)
            }),
            AgentEvent::PermissionDenied { tool, reason } => {
                json!({"type":"permission_denied","tool":tool,"reason":reason})
            }
            AgentEvent::Status(text) => json!({"type":"status","status":text}),
            AgentEvent::Diff { tool, diff } => json!({"type":"diff","tool":tool,"diff":diff}),
            AgentEvent::Usage(usage) => json!({
                "type":"usage","prompt_tokens":usage.prompt_tokens,
                "completion_tokens":usage.completion_tokens,"total_tokens":usage.total_tokens,
                "cache_read_tokens":usage.cache_read_tokens,
                "cache_write_tokens":usage.cache_write_tokens
            }),
            AgentEvent::ResponseStats {
                duration_ms,
                completion_tokens,
                estimated,
                model,
            } => json!({
                "type":"response_stats","duration_ms":duration_ms,
                "completion_tokens":completion_tokens,"estimated":estimated,"model":model
            }),
            AgentEvent::StepLimit { steps } => {
                json!({"type":"step_limit","steps":steps})
            }
            AgentEvent::TurnStopped { reason } => {
                json!({"type":"turn_stopped","reason":reason.label()})
            }
        };
        if value.get("type").is_some() {
            self.emit(value);
        }
    }

    fn init(&self, model: &str, tools: &[&str]) {
        self.emit(json!({
            "type":"system","subtype":"init","session_id":self.session_id,
            "model":model,"tools":tools
        }));
    }
}

/// Build a session by resolving a provider and model.
pub async fn build_session(
    config: &Config,
    ctx: &ToolContext,
    provider_name: Option<&str>,
    model: Option<&str>,
    agent: Option<&str>,
) -> Result<AgentSession> {
    let resolved = provider::resolve(config, provider_name, model).await?;
    let registry = ToolRegistry::for_config_at(config, &ctx.cwd);
    let mut session = AgentSession::new(
        resolved.provider,
        resolved.model,
        registry,
        ctx.clone(),
        config,
    );
    if let Some(agent) = agent {
        session.set_primary_agent_by_name(agent)?;
    }
    Ok(session)
}

pub async fn repl(
    config: Config,
    ctx: ToolContext,
    provider_name: Option<String>,
    model: Option<String>,
    agent: Option<String>,
) -> Result<()> {
    let mut session = build_session(
        &config,
        &ctx,
        provider_name.as_deref(),
        model.as_deref(),
        agent.as_deref(),
    )
    .await?;
    let input = SharedInput::new();
    session.set_approver(Arc::new(PromptApprover::new(input.clone())));
    session.set_asker(Arc::new(PromptAsker::new(input.clone())));
    let mut printer = Printer::new(Mode::Repl);
    let store = crate::state::StateStore::open().ok();
    print_banner(&session, &ctx);

    let mut line = String::new();
    loop {
        if std::io::stdin().is_terminal() {
            if std::io::stdout().is_terminal() {
                print!("\x1b[1m❯\x1b[0m ");
            } else {
                print!("> ");
            }
            let _ = std::io::stdout().flush();
        }

        let read = input
            .read_line(&mut line)
            .await
            .context("cannot read stdin")?;
        if read == 0 {
            if std::io::stdin().is_terminal() {
                println!();
            }
            break;
        }

        let command_line = line.trim();
        if command_line.is_empty() {
            continue;
        }

        if let Some(shell_command) = command_line.strip_prefix('!') {
            if shell_command.trim().is_empty() {
                printer.info("usage: !command");
            } else {
                match crate::tools::shell_state::run_capture(
                    &session.context().shell,
                    shell_command,
                    &session.context().cwd,
                    std::time::Duration::from_secs(30),
                )
                .await
                {
                    Ok((stdout, stderr, code)) => {
                        if !stdout.trim().is_empty() {
                            print!("{}", stdout);
                            if !stdout.ends_with('\n') {
                                println!();
                            }
                        }
                        if !stderr.trim().is_empty() {
                            eprint!("{}", stderr);
                        }
                        if let Some(code) = code
                            && code != 0
                        {
                            printer.info(&format!("exit {code}"));
                        }
                    }
                    Err(err) => printer.error(&format!("{err:#}")),
                }
            }
            continue;
        }
        if let Some(note) = command_line.strip_prefix('#') {
            if note.trim().is_empty() {
                printer.info("usage: # note text");
            } else if let Some(store) = &store {
                let project = session.context().cwd.display().to_string();
                match store.add_memory_candidate(&project, "note", note.trim(), None) {
                    Ok(true) => printer.info("note queued for review: /memory merge all"),
                    Ok(false) => printer.info("that note is already captured"),
                    Err(err) => printer.error(&format!("{err:#}")),
                }
            } else {
                match crate::memory::append_note(&session.context().cwd, note.trim()) {
                    Ok(path) => {
                        session.reload_memory();
                        printer.info(&format!("note saved to {}", path.display()));
                    }
                    Err(err) => printer.error(&format!("{err:#}")),
                }
            }
            continue;
        }

        if command_line.starts_with('/') {
            let keep_going =
                handle_command(&mut session, &config, &input, command_line, &mut printer).await;
            if !keep_going {
                break;
            }
            continue;
        }

        match session
            .run_turn(command_line, &mut |event| printer.event(event))
            .await
        {
            Ok(_) => {
                if let Some(store) = &store {
                    let project = session.context().cwd.display().to_string();
                    for fact in crate::autolearn::extract_facts(command_line) {
                        let _ =
                            store.add_memory_candidate(&project, fact.kind, &fact.content, None);
                    }
                }
            }
            Err(err) => {
                printer.error(&format!("{err:#}"));
            }
        }
        printer.finish();
    }

    session.finish().await;
    Ok(())
}

pub async fn run_once(
    mut config: Config,
    ctx: ToolContext,
    provider_name: Option<String>,
    model: Option<String>,
    prompt: String,
    options: RunOptions,
) -> Result<i32> {
    if matches!(options.input_format, InputFormat::Text) && prompt.trim().is_empty() {
        bail!("prompt must not be empty");
    }
    if options.plan && matches!(options.input_format, InputFormat::StreamJson) {
        bail!("--plan cannot be combined with --input-format stream-json");
    }
    if let Some(system) = &options.system_prompt {
        config.general.system_prompt = Some(system.clone());
    }
    if let Some(append) = &options.append_system_prompt {
        let base = config
            .general
            .system_prompt
            .clone()
            .unwrap_or_else(|| crate::agent::default_system_prompt(&ctx.cwd));
        config.general.system_prompt = Some(format!("{base}\n\n{append}"));
    }
    if let Some(turns) = options.max_turns {
        config.general.max_steps = turns.max(1);
    }

    let resolved = provider::resolve(&config, provider_name.as_deref(), model.as_deref()).await?;
    let mut registry = ToolRegistry::for_config_at(&config, &ctx.cwd);
    if !options.tools.is_empty() {
        registry = registry.subset(&options.tools);
    }
    if !options.disallowed_tools.is_empty() {
        registry = registry.without(&options.disallowed_tools);
    }
    let mut session = AgentSession::new(
        resolved.provider,
        resolved.model.clone(),
        registry,
        ctx,
        &config,
    );
    if let Some(agent) = options.agent.as_deref() {
        session.set_primary_agent_by_name(agent)?;
    }
    session.set_approver(Arc::new(NonInteractiveApprover::default()));
    session.set_max_budget(options.max_budget_usd);
    let session_id = uuid::Uuid::new_v4().to_string();

    let schema_spec = options
        .json_schema
        .as_deref()
        .map(schema::load)
        .transpose()?;

    let prompts: Vec<String> = match options.input_format {
        InputFormat::StreamJson => read_stream_prompts().await?,
        InputFormat::Text => vec![prompt],
    };
    if prompts.is_empty() {
        session.finish().await;
        return Ok(0);
    }

    let candidates = crate::agent::best_of::effective_candidates(&config, session.profile());
    if candidates > 1
        && matches!(options.output_format, OutputFormat::Text)
        && matches!(options.input_format, InputFormat::Text)
        && !options.plan
        && options.tools.is_empty()
        && options.json_schema.is_none()
        && prompts.len() == 1
        && !prompts[0].trim_start().starts_with('/')
        && matches!(
            config.general.approval_mode,
            ApprovalMode::FullAuto | ApprovalMode::BypassPermissions
        )
    {
        let outcome = crate::agent::best_of::run(
            &config,
            session.provider().clone(),
            session.model(),
            session.context(),
            &prompts[0],
            crate::agent::best_of::BestOfOptions {
                candidates,
                budget_tokens: config.general.best_of_budget_tokens,
                max_budget_usd: options.max_budget_usd,
            },
        )
        .await?;
        if outcome.applied {
            if !outcome.text.trim().is_empty() {
                println!("{}", outcome.text);
            }
            eprintln!(
                "best-of: applied candidate affecting {} file(s){}",
                outcome.files.len(),
                if outcome.verify.as_ref().is_some_and(|verify| verify.success) {
                    " · verified"
                } else {
                    ""
                }
            );
            session.finish().await;
            return Ok(0);
        }
        eprintln!(
            "best-of: no candidate was applied ({} generated)",
            outcome.reports.len()
        );
        session.finish().await;
        return Ok(1);
    }

    let mut emitter = match options.output_format {
        OutputFormat::Text => Emitter::Text(Printer::new(Mode::Run)),
        OutputFormat::Json => Emitter::Json,
        OutputFormat::StreamJson => Emitter::Stream(StreamWriter {
            include_partial: options.include_partial_messages,
            session_id: session_id.clone(),
        }),
    };
    if let Emitter::Stream(writer) = &emitter {
        let tools = session.registry().names();
        writer.init(&resolved.model, &tools);
    }

    let mut exit_code = 0;
    for (index, input) in prompts.into_iter().enumerate() {
        if input.trim().is_empty() {
            continue;
        }
        let mut turn_options = crate::agent::TurnOptions {
            allowed_tools: options.allowed_tools.clone(),
            ..Default::default()
        };
        let mut prompt = input;

        if prompt.trim_start().starts_with('/')
            && let Some((skill, arguments)) = session.lookup_skill(prompt.trim())
        {
            let result = session
                .run_skill(skill, &arguments, &mut |event| emitter.event(event))
                .await;
            emitter.finish();
            let code = report_turn(
                &mut emitter,
                &session,
                &session_id,
                result,
                schema_spec.as_ref(),
                index,
            );
            if code != 0 {
                exit_code = code;
                break;
            }
            continue;
        }
        if prompt.trim_start().starts_with('/')
            && let Some((command, arguments)) = session.commands().lookup(prompt.trim())
        {
            let command = command.clone();
            match session
                .commands()
                .expand(
                    &command,
                    &arguments,
                    &session.context().cwd,
                    &session.context().shell,
                )
                .await
            {
                Ok(expanded) => {
                    prompt = expanded.prompt;
                    turn_options.allowed_tools.extend(expanded.allowed_tools);
                }
                Err(err) => {
                    exit_code = 1;
                    emit_error(&mut emitter, &session_id, &err);
                    break;
                }
            }
        }

        if options.plan && index == 0 {
            let mut printer = Printer::new(Mode::Run);
            let mut generated = plan::generate_plan(&session, &prompt, &mut printer).await?;
            printer.info(&generated.render(None));
            if session.approval_mode() != ApprovalMode::FullAuto {
                bail!(
                    "plan approval is required to execute; re-run with --yes or --mode full-auto"
                );
            }
            let selected: Vec<usize> = (0..generated.steps.len()).collect();
            let outcome = crate::agent::executor::execute_plan(
                &mut session,
                &mut generated,
                &selected,
                &mut |event| emitter.event(event),
            )
            .await;
            emitter.finish();
            let code = match outcome {
                Ok(outcome) if outcome.failed == 0 && outcome.verified != Some(false) => 0,
                Ok(_) => 1,
                Err(err) => {
                    emit_error(&mut emitter, &session_id, &err);
                    1
                }
            };
            if code != 0 {
                exit_code = code;
            }
            continue;
        }

        let result = session
            .run_turn_with(&prompt, turn_options, &mut |event| emitter.event(event))
            .await;
        emitter.finish();
        let code = report_turn(
            &mut emitter,
            &session,
            &session_id,
            result,
            schema_spec.as_ref(),
            index,
        );
        if code != 0 {
            exit_code = code;
            break;
        }
    }

    session.finish().await;
    Ok(exit_code)
}

#[derive(serde::Serialize)]
struct RunResult<'a> {
    result: &'a str,
    cost: f64,
    turns: usize,
    session_id: &'a str,
    is_error: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    validation_errors: Vec<String>,
    #[serde(skip_serializing_if = "empty_slice")]
    tool_results: &'a [crate::agent::ToolRunRecord],
}

fn empty_slice<T>(value: &[T]) -> bool {
    value.is_empty()
}

fn emit_result(emitter: &mut Emitter, result: &RunResult<'_>) {
    if matches!(emitter, Emitter::Json | Emitter::Stream(_)) {
        let value = serde_json::to_value(result).unwrap_or_else(|_| json!({}));
        println!("{value}");
        let _ = std::io::stdout().flush();
    }
}

fn report_turn(
    emitter: &mut Emitter,
    session: &AgentSession,
    session_id: &str,
    result: Result<crate::agent::TurnResult>,
    schema_spec: Option<&serde_json::Value>,
    _index: usize,
) -> i32 {
    match result {
        Ok(turn) => {
            let text = turn.text.clone();
            let mut validation_errors = Vec::new();
            if let Some(schema) = schema_spec {
                match schema::extract_json(&text) {
                    Ok(value) => validation_errors = schema::validate(&value, schema),
                    Err(err) => validation_errors.push(format!("{err:#}")),
                }
            }
            let invalid = !validation_errors.is_empty();
            let outcome = RunResult {
                result: &text,
                cost: session.cost_usd(),
                turns: turn.steps,
                session_id,
                is_error: invalid,
                error: None,
                validation_errors,
                tool_results: session.tool_results(),
            };
            emit_result(emitter, &outcome);
            if invalid {
                if matches!(emitter, Emitter::Text(_)) {
                    eprintln!("error: final answer failed JSON schema validation");
                    for error in &outcome.validation_errors {
                        eprintln!("  {error}");
                    }
                }
                5
            } else if session.budget_exceeded() {
                4
            } else if session.step_limit_reached() {
                3
            } else {
                0
            }
        }
        Err(err) => {
            let code = if session.budget_exceeded() {
                4
            } else if session.step_limit_reached() {
                3
            } else {
                1
            };
            let outcome = RunResult {
                result: "",
                cost: session.cost_usd(),
                turns: 0,
                session_id,
                is_error: true,
                error: Some(format!("{err:#}")),
                validation_errors: Vec::new(),
                tool_results: session.tool_results(),
            };
            emit_result(emitter, &outcome);
            if matches!(emitter, Emitter::Text(_)) {
                eprintln!("error: {err:#}");
            }
            code
        }
    }
}

fn emit_error(emitter: &mut Emitter, session_id: &str, err: &anyhow::Error) {
    let outcome = RunResult {
        result: "",
        cost: 0.0,
        turns: 0,
        session_id,
        is_error: true,
        error: Some(format!("{err:#}")),
        validation_errors: Vec::new(),
        tool_results: &[],
    };
    emit_result(emitter, &outcome);
    if matches!(emitter, Emitter::Text(_)) {
        eprintln!("error: {err:#}");
    }
}

async fn read_stream_prompts() -> Result<Vec<String>> {
    let mut reader = tokio::io::BufReader::new(tokio::io::stdin());
    let mut line = String::new();
    let mut prompts = Vec::new();
    loop {
        line.clear();
        let read = reader
            .read_line(&mut line)
            .await
            .context("cannot read stream-json input")?;
        if read == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: serde_json::Value =
            serde_json::from_str(trimmed).context("invalid stream-json input line")?;
        let prompt = value
            .get("prompt")
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                value
                    .get("message")
                    .and_then(|message| message.get("content"))
                    .and_then(serde_json::Value::as_str)
            })
            .or_else(|| value.as_str())
            .map(str::to_string);
        if let Some(prompt) = prompt {
            prompts.push(prompt);
        }
    }
    Ok(prompts)
}

/// Generate and print a plan without executing it.
pub async fn plan_only(
    config: Config,
    ctx: ToolContext,
    provider_name: Option<String>,
    model: Option<String>,
    task: String,
    json: bool,
    agent: Option<String>,
) -> Result<()> {
    if task.trim().is_empty() {
        bail!("task must not be empty");
    }
    let session = build_session(
        &config,
        &ctx,
        provider_name.as_deref(),
        model.as_deref(),
        agent.as_deref(),
    )
    .await?;
    let plan = session
        .planner()
        .create(&task, &session.context().cwd, &session.registry().names())
        .await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&plan)?);
    } else {
        print!("{}", plan.render(None));
    }
    Ok(())
}

fn print_banner(session: &AgentSession, ctx: &ToolContext) {
    let version = env!("CARGO_PKG_VERSION");
    println!(
        "palicode {version}  provider={}  model={}  mode={}",
        session.provider().name(),
        session.model(),
        session.approval_mode()
    );
    println!("endpoint: {}", session.provider().base_url());
    let sandbox = ctx
        .sandbox_root
        .as_ref()
        .map(|root| root.display().to_string())
        .unwrap_or_else(|| "(disabled)".to_string());
    println!(
        "cwd: {}  sandbox: {}  tools: {}",
        ctx.cwd.display(),
        sandbox,
        session.registry().names().len()
    );
    println!("/help for commands  ·  /plan <task> to plan  ·  /quit to exit");
    println!();
}

/// Returns `false` when the REPL should exit.
async fn handle_command(
    session: &mut AgentSession,
    config: &Config,
    input: &SharedInput,
    command_line: &str,
    printer: &mut Printer,
) -> bool {
    let mut parts = command_line.splitn(2, char::is_whitespace);
    let command = parts
        .next()
        .unwrap_or("")
        .trim_start_matches('/')
        .to_ascii_lowercase();
    let argument = parts.next().unwrap_or("").trim();

    match command.as_str() {
        "q" | "quit" | "exit" => return false,
        "help" | "h" | "?" => print_help(),
        "clear" => {
            session.reset();
            printer.info("history cleared");
        }
        "rewind" => {
            let count = argument.parse::<usize>().unwrap_or(1).clamp(1, 10);
            match session.undo_files(count) {
                Ok(Some(summary)) => printer.info(&format!(
                    "rewound file changes from the last {count} turn(s): {summary}"
                )),
                Ok(None) => printer.info("nothing to rewind: no file history from recent turns"),
                Err(err) => printer.error(&format!("{err:#}")),
            }
        }
        "undo" => {
            let count = argument.parse::<usize>().unwrap_or(1).clamp(1, 10);
            match session.undo_files(count) {
                Ok(Some(summary)) => printer.info(&format!("undid {count} turn(s): {summary}")),
                Ok(None) => printer.info("nothing to undo"),
                Err(err) => printer.error(&format!("{err:#}")),
            }
        }
        "redo" => match session.redo_files() {
            Ok(Some(summary)) => printer.info(&format!("redid file changes: {summary}")),
            Ok(None) => printer.info("nothing to redo"),
            Err(err) => printer.error(&format!("{err:#}")),
        },
        "init" => {
            let force = argument.split_whitespace().any(|word| word == "--force");
            match crate::memory::init_memory(&session.context().cwd, force) {
                Ok(report) => {
                    session.reload_memory();
                    printer.info(&format!(
                        "wrote {} ({} bytes)",
                        report.path.display(),
                        report.bytes
                    ));
                }
                Err(err) => printer.error(&format!("{err:#}")),
            }
        }
        "memory" => {
            let mut parts = argument.split_whitespace();
            let action = parts.next().unwrap_or("");
            match action {
                "reload" => {
                    session.reload_memory();
                    printer.info("project memory reloaded");
                }
                "merge" | "dismiss" => {
                    let store = match crate::state::StateStore::open() {
                        Ok(store) => store,
                        Err(err) => {
                            printer.error(&format!("cannot open state: {err:#}"));
                            return true;
                        }
                    };
                    let cwd = session.context().cwd.clone();
                    let ids = memory_id_argument(parts.next());
                    let result = if action == "merge" {
                        crate::autolearn::merge_pending(&store, &cwd, ids.as_deref()).map(
                            |merged| format!("merged {} fact(s) into PALICODE.md", merged.len()),
                        )
                    } else {
                        crate::autolearn::dismiss_pending(&store, &cwd, ids.as_deref())
                            .map(|count| format!("dismissed {count} memory candidate(s)"))
                    };
                    match result {
                        Ok(message) => {
                            session.reload_memory();
                            printer.info(&message);
                        }
                        Err(err) => printer.error(&format!("{err:#}")),
                    }
                }
                "list" => match crate::state::StateStore::open() {
                    Ok(store) => {
                        let project = session.context().cwd.display().to_string();
                        match store.list_memory_candidates(&project, Some("pending")) {
                            Ok(candidates) if candidates.is_empty() => {
                                printer.info("no pending memory candidates")
                            }
                            Ok(candidates) => {
                                for candidate in candidates {
                                    printer.info(&format!(
                                        "[{}] ({}) {}",
                                        candidate.id, candidate.kind, candidate.content
                                    ));
                                }
                            }
                            Err(err) => printer.error(&format!("{err:#}")),
                        }
                    }
                    Err(err) => printer.error(&format!("{err:#}")),
                },
                _ => {
                    printer.info(&session.memory().summary());
                    if let Ok(store) = crate::state::StateStore::open() {
                        let project = session.context().cwd.display().to_string();
                        if let Ok(candidates) =
                            store.list_memory_candidates(&project, Some("pending"))
                            && !candidates.is_empty()
                        {
                            printer.info(&format!(
                                "{} pending memory candidate(s); use /memory merge all",
                                candidates.len()
                            ));
                        }
                    }
                }
            }
        }
        "context" => printer.info(&session.context_report()),
        "todos" => {
            let todos = session
                .context()
                .todos
                .lock()
                .map(|guard| guard.clone())
                .unwrap_or_default();
            printer.info(&crate::tools::todo::render_list(&todos));
        }
        "cost" | "usage" => {
            let input = session.total_prompt_tokens();
            let output = session.total_completion_tokens();
            let cache_read = session.total_cache_read_tokens();
            let cache_write = session.total_cache_write_tokens();
            let used = input.saturating_add(output);
            let window = crate::token::context_window_with_override(
                session.provider().name(),
                session.model(),
                config.general.context_window,
            );
            let percent = used
                .saturating_mul(100)
                .checked_div(window)
                .unwrap_or(0)
                .min(100);
            let cost = session.cost_usd();
            printer.info(&format!(
                "input:   {} tokens\noutput:  {} tokens\ncache:   {} read · {} write\ntotal:   {} tokens\ncontext: {} / {} tokens ({}%)\npricing: {}\ncost:    ${cost:.4}",
                crate::token::format_tokens(input),
                crate::token::format_tokens(output),
                crate::token::format_tokens(cache_read),
                crate::token::format_tokens(cache_write),
                crate::token::format_tokens(used),
                crate::token::format_tokens(used),
                crate::token::format_tokens(window),
                percent,
                session.pricing_summary(),
            ));
        }
        "compact" => {
            let instructions = (!argument.is_empty()).then_some(argument);
            match session.force_compact(instructions).await {
                Ok(true) => printer.info("context compacted"),
                Ok(false) => printer.info("nothing to compact yet"),
                Err(err) => printer.error(&format!("compaction failed: {err:#}")),
            }
        }
        "permissions" | "perms" => printer.info(&session.permissions_summary()),
        "processes" | "ps" => printer.info(&session.context().processes.summary()),
        "hooks" => printer.info(&session.hooks_summary()),
        "commands" => printer.info(&session.commands_summary()),
        "skills" => printer.info(&session.skills_summary()),
        "agents" => printer.info(&session.agents_summary()),
        "reload" => {
            session.reload_memory();
            session.reload_commands();
            session.reload_hooks();
            session.reload_skills();
            session.reload_agents();
            printer.info("reloaded memory, hooks, commands, skills, and agents");
        }
        "trust" => match crate::trust::trust(&session.context().cwd) {
            Ok(path) => printer.info(&format!(
                "workspace trusted (record: {}); restart to load project config/rules",
                path.display()
            )),
            Err(err) => printer.error(&format!("{err:#}")),
        },
        "plan" => {
            if argument.is_empty() {
                printer.info("usage: /plan <task>");
            } else if let Err(err) = plan::interactive(session, input, argument, printer).await {
                printer.error(&format!("{err:#}"));
            }
        }
        "mode" => {
            if argument.is_empty() {
                printer.info(&format!(
                    "approval mode: {} (suggest | auto-edit | full-auto | plan | dont-ask | bypass-permissions)",
                    session.approval_mode()
                ));
            } else if let Some(mode) = ApprovalMode::parse(argument) {
                session.set_approval_mode(mode);
                printer.info(&format!("approval mode set to {mode}"));
            } else {
                printer.error(&format!(
                    "invalid approval mode '{argument}' (suggest | auto-edit | full-auto | plan | dont-ask | bypass-permissions)"
                ));
            }
        }
        "models" => match session.provider().list_models().await {
            Ok(models) if models.is_empty() => printer.info("provider advertises no models"),
            Ok(models) => {
                for model in models {
                    let marker = if model == session.model() { "*" } else { " " };
                    println!(" {marker} {model}");
                }
            }
            Err(err) => printer.error(&format!("{err:#}")),
        },
        "model" => {
            if argument.is_empty() {
                printer.info(&format!("current model: {}", session.model()));
                printer.info("use /model <id> or /models");
            } else {
                session.set_model(argument);
                printer.info(&format!("model set to {argument}"));
            }
        }
        "provider" => {
            if argument.is_empty() {
                for provider in &config.providers.list {
                    let marker = if provider.name == session.provider().name() {
                        "*"
                    } else {
                        " "
                    };
                    println!(" {marker} {} ({})", provider.name, provider.base_url);
                }
                printer.info("use /provider <name> to switch");
            } else {
                match provider::resolve(config, Some(argument), None).await {
                    Ok(resolved) => {
                        let model = resolved.model.clone();
                        let name = resolved.provider.name().to_string();
                        session.set_provider(resolved.provider, model.clone());
                        printer.info(&format!("provider set to {name}, model {model}"));
                    }
                    Err(err) => printer.error(&format!("{err:#}")),
                }
            }
        }
        "tools" => {
            for name in session.registry().names() {
                if let Some(tool) = session.registry().get(name) {
                    let description = tool.description().lines().next().unwrap_or("");
                    let kind = if tool.read_only() { "ro" } else { "rw" };
                    println!("  {name:<14} [{kind}] {description}");
                }
            }
        }
        "system" => {
            if argument.is_empty() {
                println!("{}", session.system_prompt());
            } else {
                session.set_system_prompt(argument);
                printer.info("system prompt updated; history cleared");
            }
        }
        "cwd" => println!("{}", session.context().cwd.display()),
        "history" => {
            let count = session.messages().len().saturating_sub(1);
            printer.info(&format!("{count} messages in history"));
        }
        other => {
            if let Some((skill, arguments)) = session.lookup_skill(command_line) {
                if let Err(err) = session
                    .run_skill(skill, &arguments, &mut |event| printer.event(event))
                    .await
                {
                    printer.error(&format!("{err:#}"));
                }
                printer.finish();
                return true;
            }
            let Some((command, arguments)) = session.commands().lookup(command_line) else {
                printer.error(&format!("unknown command /{other} (try /help)"));
                return true;
            };
            let command = command.clone();
            let cwd = session.context().cwd.clone();
            let shell = session.context().shell.clone();
            match session
                .commands()
                .expand(&command, &arguments, &cwd, &shell)
                .await
            {
                Ok(expanded) => {
                    let options = crate::agent::TurnOptions {
                        allowed_tools: expanded.allowed_tools,
                        ..Default::default()
                    };
                    if let Err(err) = session
                        .run_turn_with(&expanded.prompt, options, &mut |event| printer.event(event))
                        .await
                    {
                        printer.error(&format!("{err:#}"));
                    }
                    printer.finish();
                }
                Err(err) => printer.error(&format!("{err:#}")),
            }
        }
    }
    true
}

fn memory_id_argument(value: Option<&str>) -> Option<Vec<i64>> {
    match value {
        None | Some("all") => None,
        Some(value) => value.parse::<i64>().ok().map(|id| vec![id]),
    }
}

fn print_help() {
    println!(
        "\
Commands:
  /plan <task>       Generate a plan, review/edit/approve it, then execute
  /init [--force]    Analyze the repo and write PALICODE.md
  /memory [reload|list|merge|dismiss] [id|all]
                     Review, merge, or dismiss auto-memory candidates
  /context           Show the context-window meter and category breakdown
  /todos             Show the session todo list
  /cost, /usage      Show token usage and session cost
  /compact [focus]   Summarize history now, optionally with focus instructions
  /permissions       Show effective permission rules
  /hooks             Show configured lifecycle hooks
  /commands          List custom slash commands
  /skills            List reusable skills
  /agents            List custom agent definitions
  /reload            Reload memory, hooks, commands, skills, and agents
  /trust             Trust this workspace so .palicode config/rules load
  /mode [mode]       Show or set mode (suggest | auto-edit | full-auto | plan | dont-ask | bypass-permissions)
  /help              Show this help
  /models            List models advertised by the current provider
  /model <id>        Switch model
  /provider [name]   List or switch provider
  /tools             List available tools
  /system [prompt]   Show or replace the system prompt (clears history)
  /clear             Clear conversation history
  /rewind            Restore files mutated by the last turn
  /undo [n]          Undo up to n turns of file changes
  /redo              Redo the most recently undone turn
  /cwd               Show the workspace directory
  /history           Show message count
  /quit              Exit (also Ctrl-D)

Plan review: a=all, n=none, 1 2 3=toggle, e N text, r N M, d N, y=execute, q=cancel.
Everything else is sent to the model. Mutating tools follow the approval mode."
    );
}
