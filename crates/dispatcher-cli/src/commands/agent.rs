//! `dispatch agent`: the built-in agent from the terminal (ARCHITECTURE.md
//! §8, §8b).
//!
//! - `dispatch agent "PROMPT"` runs one turn; `-` or a pipe reads the prompt
//!   from stdin; no prompt on a terminal starts a REPL.
//! - Each turn is an `agent.run` job (`spawn_job`) followed through the event
//!   stream, filtered by session: `AgentDelta` text on stdout, progress and
//!   tool calls on stderr, `ApprovalRequested` answered inline.
//! - `login`, `logout`, `status`, `sessions`, `show` manage credentials and
//!   transcripts.
//!
//! The agent needs someone to answer approvals, so unlike `run` it uses the
//! daemon by default, starting it if needed. `--no-daemon` runs an embedded
//! host whose approvals this command answers itself (or, without a
//! terminal, denies at once).

use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anstream::{eprintln, println};
use anstyle::AnsiColor;
use anyhow::Context;
use clap::{Args, Subcommand, ValueEnum};
use dispatcher_agent::AgentRunOutput;
use dispatcher_agent::credentials::{
    CredentialKind, CredentialResolver, CredentialSource, EnvLookup, secret_key,
};
use dispatcher_agent::session::{SessionSummary, SessionView, ViewEntry};
use dispatcher_core::action::{ActionError, ApprovalDecision, Caller, Invocation, JobId, JobState};
use dispatcher_core::events::Event;
use dispatcher_core::find_root;
use dispatcher_core::secrets::{MemorySecretStore, SecretStore};
use dispatcher_host::{ApprovalMode, SecretStoreChoice, default_secret_store};
use dispatcher_protocol::Backend;
use futures::StreamExt;
use serde_json::{Value, json};

use crate::backend::{BackendMode, OpenedBackend, open_backend_with, secrets_from_env};
use crate::cli::GlobalArgs;
use crate::commands::console::{
    StdinLines, approval_hint, dim, parse_answer, print_approval_prompt, respond, short_json,
    shorten, style,
};
use crate::commands::{
    block_on, caller, code_for, invoke, open, open_workspace, stdout_is_tty, to_json,
    workspace_root,
};
use crate::daemon_spawn::SpawnOptions;
use crate::exit::{Code, Exit};

const AGENT_EXAMPLES: &str = "\
Examples:
  dispatch agent \"create a request that lists users and send it\"
  dispatch agent login
  dispatch agent status";

const AGENT_HELP: &str = "\
Examples:
  dispatch agent \"create a request that lists users and send it\"
  dispatch agent login
  dispatch agent status

Modes:
  dispatch agent \"PROMPT\"      one turn, then exit
  echo PROMPT | dispatch agent  the prompt from stdin (also `dispatch agent -`)
  dispatch agent               a REPL on a terminal: `\\` at the end of a line
                               continues it, /new starts a new session, /exit quits

Approvals:
  Write and network actions the agent calls wait for your approval. On a
  terminal you are asked inline; otherwise approve in the Dispatcher app or
  with `dispatch approvals`. The agent uses the daemon (started if needed);
  with --no-daemon this process answers its own approvals, and without a
  terminal they are denied.

Credentials (first found wins):
  1. the keychain: `dispatch agent login`
  2. ANTHROPIC_API_KEY (OPENAI_API_KEY for --provider openai)
  3. `ant auth login` (the Anthropic CLI, if `ant` is on PATH)
  `dispatch agent status` shows which one would be used.

Exit codes:
  0    the turn ended normally (end_turn)
  1    refusal, max_tokens, max_iterations, or a failed run
  2    usage error, or no credentials
  130  cancelled with Ctrl-C";

#[derive(Debug, Args)]
#[command(
    args_conflicts_with_subcommands = true,
    after_help = AGENT_EXAMPLES,
    after_long_help = AGENT_HELP
)]
pub struct AgentArgs {
    #[command(subcommand)]
    pub command: Option<AgentCommand>,
    #[command(flatten)]
    pub run: AgentRunArgs,
}

#[derive(Debug, Args)]
pub struct AgentRunArgs {
    /// The prompt. `-` reads it from stdin (so does piping into stdin);
    /// omit it on a terminal for a REPL.
    #[arg(value_name = "PROMPT")]
    pub prompt: Option<String>,
    /// Continue this session (see `dispatch agent sessions`).
    #[arg(long, value_name = "ID")]
    pub session: Option<String>,
    /// The model. Default: the configured one (agent.toml).
    #[arg(long, value_name = "MODEL")]
    pub model: Option<String>,
    /// low | medium | high | xhigh | max.
    #[arg(long, value_name = "LEVEL")]
    pub effort: Option<String>,
    /// The provider. Default: the session's, else the configured one.
    #[arg(long, value_enum)]
    pub provider: Option<ProviderArg>,
    /// The workspace to focus on (or a directory inside it). Default: the
    /// workspace containing the current directory, if any.
    #[arg(long, short, value_name = "DIR")]
    pub workspace: Option<PathBuf>,
    /// Print only the final `agent.run` output, as JSON, on stdout.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ProviderArg {
    /// The Anthropic Messages API.
    Anthropic,
    /// OpenAI-compatible chat completions (OpenAI, Ollama, LM Studio).
    #[value(alias = "openai_compat", alias = "openai-compat")]
    Openai,
}

impl ProviderArg {
    fn as_input(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::Openai => "openai_compat",
        }
    }

    /// The keychain name (`api-key/<name>`).
    fn key_name(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::Openai => "openai",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Anthropic => "Anthropic",
            Self::Openai => "OpenAI",
        }
    }

    fn env_var(self) -> &'static str {
        match self {
            Self::Anthropic => "ANTHROPIC_API_KEY",
            Self::Openai => "OPENAI_API_KEY",
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum AgentCommand {
    /// Store a provider API key in the keychain (input hidden).
    Login(LoginArgs),
    /// Remove a stored provider API key from the keychain.
    Logout(ProviderOnly),
    /// Show which credential the agent would use, without revealing it.
    Status,
    /// List agent sessions, most recent first.
    Sessions(JsonFlag),
    /// Print a session's transcript.
    Show(ShowArgs),
}

#[derive(Debug, Args)]
pub struct LoginArgs {
    #[arg(long, value_enum, default_value = "anthropic")]
    pub provider: ProviderArg,
    /// Read the key from stdin instead of prompting (automatic when stdin
    /// is not a terminal).
    #[arg(long)]
    pub stdin: bool,
}

#[derive(Debug, Args)]
pub struct ProviderOnly {
    #[arg(long, value_enum, default_value = "anthropic")]
    pub provider: ProviderArg,
}

#[derive(Debug, Args)]
pub struct JsonFlag {
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct ShowArgs {
    /// The session id.
    pub id: String,
    /// Print the transcript as JSON (`agent.session` output).
    #[arg(long)]
    pub json: bool,
}

pub fn run(global: &GlobalArgs, args: &AgentArgs) -> anyhow::Result<Code> {
    match &args.command {
        None => block_on(global, agent(global, &args.run)),
        Some(AgentCommand::Login(login)) => {
            // Read the key before starting anything, so the prompt is the
            // first thing the user sees.
            let key = read_key(login)?;
            block_on(global, store_key(global, login.provider, key))
        }
        Some(AgentCommand::Logout(p)) => block_on(global, delete_key(global, p.provider)),
        Some(AgentCommand::Status) => block_on(global, status(global)),
        Some(AgentCommand::Sessions(flag)) => block_on(global, sessions(global, flag.json)),
        Some(AgentCommand::Show(show)) => block_on(global, show_session(global, show)),
    }
}

// ---------------------------------------------------------------------------
// Running

/// How the prompt arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// From the command line.
    OneShot,
    /// From stdin (`-` or a pipe).
    Piped,
    /// A REPL on the terminal.
    Repl,
}

/// Everything a turn needs.
struct Turns {
    backend: Arc<dyn Backend>,
    session: String,
    args_input: Value,
    json: bool,
    /// Whether approvals can be answered on this terminal.
    can_prompt: bool,
    stdin: StdinLines,
}

/// How a turn ended.
enum TurnEnd {
    Done(AgentRunOutput),
    Failed(ActionError),
    Cancelled,
}

async fn agent(global: &GlobalArgs, args: &AgentRunArgs) -> anyhow::Result<Code> {
    let stdin_tty = std::io::stdin().is_terminal();
    let stderr_tty = std::io::stderr().is_terminal();
    let mode = match args.prompt.as_deref() {
        Some("-") => Mode::Piped,
        Some(_) => Mode::OneShot,
        None if stdin_tty => Mode::Repl,
        None => Mode::Piped,
    };
    if mode == Mode::Repl && args.json {
        return Err(Exit::usage("--json needs a prompt (an argument or stdin)").into());
    }
    let prompt = match mode {
        Mode::OneShot => args.prompt.clone(),
        Mode::Piped => {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .context("cannot read the prompt from stdin")?;
            Some(text)
        }
        Mode::Repl => None,
    };
    if let Some(p) = &prompt
        && p.trim().is_empty()
    {
        return Err(Exit::usage("the prompt is empty").into());
    }
    if let Some(effort) = &args.effort
        && !["low", "medium", "high", "xhigh", "max"].contains(&effort.as_str())
    {
        return Err(Exit::usage(format!(
            "--effort must be low, medium, high, xhigh or max, not {effort:?}"
        ))
        .into());
    }
    if let Some(id) = &args.session
        && !dispatcher_agent::session::valid_id(id)
    {
        return Err(Exit::usage(format!(
            "invalid session id {id:?}: use letters, digits, - and _ (at most 64)"
        ))
        .into());
    }

    // Inline approvals need the terminal on both ends; a piped prompt has
    // used up stdin.
    let can_prompt = stdin_tty && stderr_tty && mode != Mode::Piped;
    let backend_mode = if global.no_daemon {
        BackendMode::Embedded
    } else {
        BackendMode::Daemon
    };
    let approvals = if can_prompt {
        ApprovalMode::Interactive
    } else {
        ApprovalMode::NoResponder
    };
    let spawn = SpawnOptions {
        verbose: global.verbose,
        ..SpawnOptions::default()
    };
    let opened = open_backend_with(backend_mode, &global.socket_path()?, &spawn, approvals).await?;
    let OpenedBackend { backend, kind } = opened;
    if let crate::backend::BackendKind::Daemon { pid, started: true } = kind {
        eprintln!("started the daemon (pid {pid})");
    }

    // The workspace hint: explicit, else the one we're in (if any).
    let cwd = std::env::current_dir()?;
    let root = match &args.workspace {
        Some(dir) => Some(workspace_root(Some(dir), &cwd)?),
        None => find_root(&cwd),
    };
    let workspace = match root {
        Some(root) => match open_workspace(&*backend, &root).await {
            Ok(ws) => Some(ws.workspace.root),
            Err(e) if args.workspace.is_some() => return Err(e),
            Err(e) => {
                tracing::warn!(error = %e, "not focusing the agent on the current workspace");
                None
            }
        },
        None => None,
    };

    let mut input = json!({});
    for (key, value) in [
        ("model", args.model.as_deref()),
        ("effort", args.effort.as_deref()),
        ("provider", args.provider.map(ProviderArg::as_input)),
        ("workspace", workspace.as_deref()),
    ] {
        if let Some(value) = value {
            input[key] = json!(value);
        }
    }
    let mut turns = Turns {
        backend,
        session: args.session.clone().unwrap_or_else(new_session_id),
        args_input: input,
        json: args.json,
        can_prompt,
        stdin: StdinLines::new(),
    };

    match prompt {
        Some(prompt) => {
            let end = turns.run(&prompt).await?;
            Ok(turns.finish(end, args.provider))
        }
        None => repl(&mut turns, args.provider).await,
    }
}

fn new_session_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

async fn repl(turns: &mut Turns, provider: Option<ProviderArg>) -> anyhow::Result<Code> {
    let d = dim();
    eprintln!(
        "{d}Dispatcher agent · session {} · /new starts a new session, /exit quits, \\ at the end of a line continues it{d:#}",
        turns.session
    );
    loop {
        let prompt = match read_prompt(&mut turns.stdin).await {
            Prompted::Text(prompt) => prompt,
            Prompted::Eof => return Ok(Code::OK),
            Prompted::Interrupted => return Ok(Code::INTERRUPTED),
        };
        let trimmed = prompt.trim();
        match trimmed {
            "" => continue,
            "/exit" | "/quit" => return Ok(Code::OK),
            "/new" => {
                turns.session = new_session_id();
                eprintln!("{d}new session {}{d:#}", turns.session);
                continue;
            }
            other if other.starts_with('/') && !other.contains(char::is_whitespace) => {
                eprintln!("unknown command {other}: /new starts a new session, /exit quits");
                continue;
            }
            _ => {}
        }
        let end = turns.run(&prompt).await?;
        match &end {
            TurnEnd::Failed(e) if is_no_credentials(e) => return Ok(turns.finish(end, provider)),
            _ => {
                turns.finish(end, provider);
            }
        }
    }
}

/// What the REPL read.
enum Prompted {
    Text(String),
    Eof,
    Interrupted,
}

/// Reads one prompt in the REPL: `> `, with `\` continuing onto the next
/// line.
async fn read_prompt(stdin: &mut StdinLines) -> Prompted {
    let mut text = String::new();
    let mut first = true;
    loop {
        {
            let mut err = std::io::stderr();
            let _ = write!(err, "{}", if first { "> " } else { ". " });
            let _ = err.flush();
        }
        let line = tokio::select! {
            line = stdin.recv() => line,
            _ = tokio::signal::ctrl_c() => {
                eprintln!();
                return Prompted::Interrupted;
            }
        };
        let Some(line) = line else {
            eprintln!();
            return if text.trim().is_empty() {
                Prompted::Eof
            } else {
                Prompted::Text(text)
            };
        };
        first = false;
        match line.strip_suffix('\\') {
            Some(head) => {
                text.push_str(head);
                text.push('\n');
            }
            None => {
                text.push_str(&line);
                return Prompted::Text(text);
            }
        }
    }
}

/// Tracks what's on the terminal, so stderr lines never land in the middle
/// of streamed answer text.
#[derive(Default)]
struct Screen {
    /// stdout has text without a trailing newline.
    out_open: bool,
    /// stderr has dim progress text without a trailing newline.
    err_open: bool,
}

impl Screen {
    fn text(&mut self, text: &str, json: bool) {
        if json || text.is_empty() {
            return;
        }
        self.close_err();
        let mut out = std::io::stdout();
        let _ = out.write_all(text.as_bytes());
        let _ = out.flush();
        self.out_open = !text.ends_with('\n');
    }

    fn thinking(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.close_out();
        let d = dim();
        let mut err = anstream::stderr();
        let _ = write!(err, "{d}{text}{d:#}");
        let _ = err.flush();
        self.err_open = !text.ends_with('\n');
    }

    /// A whole line on stderr.
    fn line(&mut self, line: &str) {
        self.close_out();
        self.close_err();
        let mut err = anstream::stderr();
        let _ = writeln!(err, "{line}");
    }

    fn close_out(&mut self) {
        if self.out_open {
            println!();
            self.out_open = false;
        }
    }

    fn close_err(&mut self) {
        if self.err_open {
            eprintln!();
            self.err_open = false;
        }
    }

    fn close(&mut self) {
        self.close_out();
        self.close_err();
    }
}

/// A pending approval of this session's agent.
struct Pending {
    approval_id: String,
    caller: Caller,
    action: String,
    input: Value,
    grantable: bool,
    grant_scope: Option<String>,
}

impl Turns {
    /// Runs one `agent.run` job and follows it to the end.
    async fn run(&mut self, prompt: &str) -> anyhow::Result<TurnEnd> {
        let backend = Arc::clone(&self.backend);
        // Subscribe first, so no event of the run is missed.
        let mut events = backend
            .subscribe()
            .await
            .map_err(|e| anyhow::anyhow!("cannot subscribe to events: {e}"))?;
        let mut input = self.args_input.clone();
        input["session"] = json!(self.session);
        input["prompt"] = json!(prompt);
        let job = backend
            .spawn_job(Invocation::new("agent.run", input, caller()))
            .await
            .map_err(|e| anyhow::anyhow!("cannot start agent.run: {e}"))?;
        tracing::debug!(%job, session = %self.session, "agent.run started");

        let mut screen = Screen::default();
        let mut queue: std::collections::VecDeque<Pending> = Default::default();
        let mut prompting: Option<Pending> = None;
        let mut hinted = std::collections::HashSet::new();
        let mut poll = tokio::time::interval(Duration::from_millis(500));
        let ctrl_c = tokio::signal::ctrl_c();
        tokio::pin!(ctrl_c);

        loop {
            if prompting.is_none()
                && let Some(next) = queue.pop_front()
            {
                screen.close();
                self.stdin.discard_pending();
                print_approval_prompt(
                    &next.caller,
                    &next.action,
                    &next.input,
                    next.grantable,
                    next.grant_scope.as_deref(),
                );
                prompting = Some(next);
            }
            let answering = prompting.is_some() && !self.stdin.at_eof();
            tokio::select! {
                biased;
                _ = &mut ctrl_c => {
                    screen.close();
                    if prompting.is_some() {
                        eprintln!();
                    }
                    let _ = backend.cancel_job(job.clone()).await;
                    wait_finished(&*backend, &job).await;
                    return Ok(TurnEnd::Cancelled);
                }
                line = self.stdin.recv(), if answering => {
                    let Some(pending) = &prompting else { continue };
                    let Some(line) = line else {
                        eprintln!();
                        screen.line(&approval_hint(&pending.action, &pending.approval_id));
                        prompting = None;
                        continue;
                    };
                    let Some(decision) = parse_answer(&line) else {
                        print_approval_prompt(&pending.caller, &pending.action, &pending.input, pending.grantable, pending.grant_scope.as_deref());
                        continue;
                    };
                    let id = pending.approval_id.clone();
                    prompting = None;
                    match respond(&*backend, &id, decision, None).await {
                        Ok(_) => {}
                        Err(e) => screen.line(&format!("could not answer the approval: {}", e.message)),
                    }
                    if decision == ApprovalDecision::Deny {
                        let r = style(AnsiColor::Red);
                        screen.line(&format!("{r}denied{r:#}"));
                    }
                }
                event = events.next() => {
                    let Some(event) = event else {
                        screen.close();
                        anyhow::bail!("lost the connection to the daemon while the agent was running");
                    };
                    let Ok(event) = event else { continue };
                    match event {
                        Event::JobFinished { job_id, .. } if job_id == job => {
                            screen.close();
                            return self.result(&job).await;
                        }
                        other => self.on_event(other, &mut screen, &mut queue, &mut prompting, &mut hinted),
                    }
                }
                _ = poll.tick() => {
                    // A fallback in case JobFinished was dropped (lag).
                    if let Ok(Some(j)) = backend.job(job.clone()).await
                        && j.state.is_finished()
                    {
                        // Let streamed events still in flight print first.
                        drain(&mut events, self, &mut screen, &mut queue, &mut prompting, &mut hinted).await;
                        screen.close();
                        return self.result(&job).await;
                    }
                }
            }
        }
    }

    fn on_event(
        &self,
        event: Event,
        screen: &mut Screen,
        queue: &mut std::collections::VecDeque<Pending>,
        prompting: &mut Option<Pending>,
        hinted: &mut std::collections::HashSet<String>,
    ) {
        let ours = |s: &str| s == self.session;
        match event {
            Event::AgentDelta { session, text } if ours(&session) => screen.text(&text, self.json),
            Event::AgentThinking { session, text } if ours(&session) => screen.thinking(&text),
            Event::AgentToolCall {
                session,
                action,
                input,
                ..
            } if ours(&session) => {
                let c = style(AnsiColor::Cyan);
                screen.line(&format!("{c}→ {action}{c:#} {}", short_json(&input, 100)));
            }
            Event::AgentToolResult {
                session,
                ok,
                summary,
                ..
            } if ours(&session) => {
                let line = if ok {
                    let g = style(AnsiColor::Green);
                    format!("{g}✓{g:#} {}", shorten(&summary, 160))
                } else {
                    let r = style(AnsiColor::Red);
                    format!("{r}✗{r:#} {}", shorten(&summary, 160))
                };
                screen.line(&line);
            }
            Event::ApprovalRequested {
                approval_id,
                caller,
                action,
                input,
                grantable,
                grant_scope,
                ..
            } if matches!(&caller, Caller::Agent { session } if ours(session)) => {
                if self.can_prompt && !self.stdin.at_eof() {
                    queue.push_back(Pending {
                        approval_id,
                        caller,
                        action,
                        input,
                        grantable,
                        grant_scope,
                    });
                } else if hinted.insert(approval_id.clone()) {
                    let y = style(AnsiColor::Yellow);
                    screen.line(&format!("{y}{}{y:#}", approval_hint(&action, &approval_id)));
                }
            }
            Event::ApprovalResolved {
                approval_id,
                decision,
                by,
                ..
            } => {
                queue.retain(|p| p.approval_id != approval_id);
                if prompting
                    .as_ref()
                    .is_some_and(|p| p.approval_id == approval_id)
                {
                    *prompting = None;
                    let who = by
                        .as_ref()
                        .map(crate::commands::console::caller_label)
                        .unwrap_or_else(|| "nobody".into());
                    eprintln!();
                    let decision = serde_json::to_value(decision)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_owned))
                        .unwrap_or_default();
                    screen.line(&format!("answered elsewhere ({decision} by {who})"));
                }
            }
            _ => {}
        }
    }

    async fn result(&self, job: &JobId) -> anyhow::Result<TurnEnd> {
        let job = self
            .backend
            .job(job.clone())
            .await
            .map_err(|e| anyhow::anyhow!("cannot read the agent.run job: {e}"))?
            .ok_or_else(|| anyhow::anyhow!("the agent.run job {job} disappeared"))?;
        Ok(match job.state {
            JobState::Succeeded(value) => {
                TurnEnd::Done(serde_json::from_value(value).context("unexpected agent.run output")?)
            }
            JobState::Failed(e) if e.code == dispatcher_core::action::ErrorCode::Cancelled => {
                TurnEnd::Cancelled
            }
            JobState::Failed(e) => TurnEnd::Failed(e),
            JobState::Cancelled => TurnEnd::Cancelled,
            JobState::Queued | JobState::Running => {
                anyhow::bail!("the agent.run job {} is still running", job.id)
            }
        })
    }

    /// Prints the outcome (JSON or footer) and returns the exit code.
    fn finish(&self, end: TurnEnd, provider: Option<ProviderArg>) -> Code {
        match end {
            TurnEnd::Done(out) => {
                if self.json {
                    match to_json(&out, stdout_is_tty()) {
                        Ok(text) => println!("{text}"),
                        Err(e) => eprintln!("error: {e}"),
                    }
                }
                footer(&out);
                match out.stop_reason.as_str() {
                    "end_turn" => Code::OK,
                    "cancelled" => Code::INTERRUPTED,
                    _ => Code::FAILED,
                }
            }
            TurnEnd::Cancelled => {
                eprintln!("cancelled");
                let d = dim();
                eprintln!(
                    "{d}continue with `dispatch agent --session {}`{d:#}",
                    self.session
                );
                Code::INTERRUPTED
            }
            TurnEnd::Failed(e) if is_no_credentials(&e) => {
                let provider = provider.unwrap_or(if e.message.starts_with("openai") {
                    ProviderArg::Openai
                } else {
                    ProviderArg::Anthropic
                });
                eprintln!("error: {}", e.message);
                eprintln!("{}", setup_steps(provider));
                Code::USAGE
            }
            TurnEnd::Failed(e) => {
                let r = style(AnsiColor::Red);
                let mut err = anstream::stderr();
                let kind = e
                    .details
                    .as_ref()
                    .and_then(|d| d.get("kind"))
                    .and_then(Value::as_str)
                    .map(|k| format!(" ({k})"))
                    .unwrap_or_default();
                let _ = writeln!(err, "{r}error{r:#}{kind}: {}", e.message);
                let d = dim();
                let _ = writeln!(err, "{d}session {}{d:#}", self.session);
                code_for(e.code)
            }
        }
    }
}

/// Handles events already in the stream without waiting for more.
async fn drain(
    events: &mut dispatcher_protocol::EventStream,
    turns: &Turns,
    screen: &mut Screen,
    queue: &mut std::collections::VecDeque<Pending>,
    prompting: &mut Option<Pending>,
    hinted: &mut std::collections::HashSet<String>,
) {
    while let Ok(Some(Ok(event))) =
        tokio::time::timeout(Duration::from_millis(100), events.next()).await
    {
        turns.on_event(event, screen, queue, prompting, hinted);
    }
}

/// Waits (briefly) for a cancelled job to end, so its transcript is saved.
async fn wait_finished(backend: &dyn Backend, job: &JobId) {
    for _ in 0..40 {
        match backend.job(job.clone()).await {
            Ok(Some(j)) if !j.state.is_finished() => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            _ => return,
        }
    }
}

fn is_no_credentials(e: &ActionError) -> bool {
    e.details
        .as_ref()
        .and_then(|d| d.get("kind"))
        .and_then(Value::as_str)
        == Some("no_credentials")
}

/// What to do when no credential was found.
fn setup_steps(provider: ProviderArg) -> String {
    match provider {
        ProviderArg::Anthropic => "\
Set up Anthropic credentials, any one of:
  1. ant auth login                      sign in with the Anthropic CLI (used if `ant` is on PATH)
  2. export ANTHROPIC_API_KEY=sk-ant-…   an API key in the environment
  3. dispatch agent login                store an API key in the keychain
Then check with `dispatch agent status`."
            .to_owned(),
        ProviderArg::Openai => "\
Set up OpenAI credentials, any one of:
  1. export OPENAI_API_KEY=sk-…               an API key in the environment
  2. dispatch agent login --provider openai   store an API key in the keychain
Then check with `dispatch agent status`."
            .to_owned(),
    }
}

/// `end_turn · 2 tool calls · 1234 in / 56 out tokens`, then how to continue.
fn footer(out: &AgentRunOutput) {
    let d = dim();
    let calls = match out.tool_calls {
        1 => "1 tool call".to_owned(),
        n => format!("{n} tool calls"),
    };
    let u = &out.usage;
    let mut tokens = format!("{} in / {} out tokens", u.input_tokens, u.output_tokens);
    if u.cache_read_input_tokens > 0 {
        tokens.push_str(&format!(" ({} cached)", u.cache_read_input_tokens));
    }
    let reason = if out.stop_reason == "end_turn" {
        out.stop_reason.clone()
    } else {
        let y = style(AnsiColor::Yellow);
        format!("{d:#}{y}{}{y:#}{d}", out.stop_reason)
    };
    let mut err = anstream::stderr();
    let _ = writeln!(
        err,
        "{d}{reason} · {calls} · {tokens} · session {}{d:#}",
        out.session
    );
    let _ = writeln!(
        err,
        "{d}continue with `dispatch agent --session {}`{d:#}",
        out.session
    );
}

// ---------------------------------------------------------------------------
// Credentials

fn read_key(args: &LoginArgs) -> anyhow::Result<String> {
    let key = if args.stdin || !std::io::stdin().is_terminal() {
        let mut line = String::new();
        std::io::stdin()
            .read_line(&mut line)
            .context("cannot read the key from stdin")?;
        line
    } else {
        rpassword::prompt_password(format!(
            "{} API key (input hidden): ",
            args.provider.label()
        ))
        .context("cannot read the key from the terminal")?
    };
    let key = key.trim().to_owned();
    if key.is_empty() {
        return Err(Exit::usage("no key given").into());
    }
    Ok(key)
}

fn key_input(provider: ProviderArg) -> Value {
    let key = secret_key(provider.key_name());
    json!({
        "workspace_id": key.workspace_id,
        "environment": key.environment,
        "name": key.name,
    })
}

fn key_location(provider: ProviderArg) -> String {
    let key = secret_key(provider.key_name());
    format!("service {}, account {}", key.service(), key.account())
}

async fn store_key(
    global: &GlobalArgs,
    provider: ProviderArg,
    key: String,
) -> anyhow::Result<Code> {
    let OpenedBackend { backend, .. } = open(global).await?;
    let mut input = key_input(provider);
    input["value"] = json!(key);
    drop(key);
    match invoke(&*backend, "secret.set", input).await {
        Ok(_) => {
            eprintln!(
                "stored the {} API key in the keychain ({})",
                provider.label(),
                key_location(provider)
            );
            Ok(Code::OK)
        }
        Err(e) => {
            eprintln!("error: {}", e.message);
            Ok(code_for(e.code))
        }
    }
}

async fn delete_key(global: &GlobalArgs, provider: ProviderArg) -> anyhow::Result<Code> {
    let OpenedBackend { backend, .. } = open(global).await?;
    match invoke(&*backend, "secret.delete", key_input(provider)).await {
        Ok(_) => {
            eprintln!(
                "removed the {} API key from the keychain ({})",
                provider.label(),
                key_location(provider)
            );
            Ok(Code::OK)
        }
        Err(e) => {
            eprintln!("error: {}", e.message);
            Ok(code_for(e.code))
        }
    }
}

/// The secret store this process would read: the same as an embedded host.
fn local_secret_store() -> anyhow::Result<Arc<dyn SecretStore>> {
    Ok(match secrets_from_env()? {
        None | Some(SecretStoreChoice::Keychain) => Arc::new(default_secret_store()),
        Some(SecretStoreChoice::Memory) => Arc::new(MemorySecretStore::new()),
        Some(SecretStoreChoice::Custom(store)) => store,
    })
}

/// The configured provider (`anthropic` or `openai_compat`) and where its
/// credential would come from in this shell (`None`: nowhere), for the
/// `dispatch` status screen. Never prints the value.
pub async fn configured_credential(
    backend: &dyn Backend,
) -> anyhow::Result<(String, Option<String>)> {
    let config = invoke(backend, "agent.config", json!({}))
        .await
        .map_err(|e| anyhow::anyhow!("agent.config: {e}"))?;
    let configured = config["config"]["provider"]
        .as_str()
        .unwrap_or("anthropic")
        .to_owned();
    let (provider, kind) = if configured == "openai_compat" {
        (ProviderArg::Openai, CredentialKind::OpenAi)
    } else {
        (ProviderArg::Anthropic, CredentialKind::Anthropic)
    };
    let resolver = CredentialResolver::new(kind, Some(local_secret_store()?), EnvLookup::Process);
    let source = match resolver.resolve().await {
        Ok((_, CredentialSource::SecretStore)) => Some("keychain".to_owned()),
        Ok((_, CredentialSource::Env)) => Some(format!("environment ({})", provider.env_var())),
        Ok((_, CredentialSource::AntCli)) => Some("`ant auth login` profile".to_owned()),
        Ok((_, CredentialSource::None)) | Err(_) => None,
    };
    Ok((configured, source))
}

async fn status(global: &GlobalArgs) -> anyhow::Result<Code> {
    let OpenedBackend { backend, kind } = open(global).await?;
    let config = invoke(&*backend, "agent.config", json!({}))
        .await
        .map_err(|e| anyhow::anyhow!("agent.config: {e}"))?;
    let configured = config["config"]["provider"]
        .as_str()
        .unwrap_or("anthropic")
        .to_owned();
    let store = local_secret_store()?;
    let mut code = Code::OK;
    println!(
        "provider: {configured} (config: {})",
        config["config_path"].as_str().unwrap_or("?")
    );
    for (provider, kind_, model_key) in [
        (
            ProviderArg::Anthropic,
            CredentialKind::Anthropic,
            "anthropic",
        ),
        (ProviderArg::Openai, CredentialKind::OpenAi, "openai_compat"),
    ] {
        let model = config["config"][model_key]["model"].as_str().unwrap_or("?");
        let resolver = CredentialResolver::new(kind_, Some(Arc::clone(&store)), EnvLookup::Process);
        let source = match resolver.resolve().await {
            Ok((_, CredentialSource::SecretStore)) => {
                format!("keychain ({})", key_location(provider))
            }
            Ok((_, CredentialSource::Env)) => format!("environment ({})", provider.env_var()),
            Ok((_, CredentialSource::AntCli)) => {
                "`ant auth login` profile (ant auth print-credentials)".to_owned()
            }
            Ok((_, CredentialSource::None)) | Err(_) => {
                if provider.as_input() == configured {
                    code = Code::USAGE;
                }
                "none".to_owned()
            }
        };
        println!(
            "{:<10} model {model}; credential: {source}",
            provider.key_name()
        );
    }
    if kind.is_daemon() {
        let d = dim();
        println!(
            "{d}checked in this shell; the running daemon reads the same keychain but its own environment{d:#}"
        );
    }
    if code != Code::OK {
        let provider = if configured == "openai_compat" {
            ProviderArg::Openai
        } else {
            ProviderArg::Anthropic
        };
        eprintln!("{}", setup_steps(provider));
    }
    Ok(code)
}

// ---------------------------------------------------------------------------
// Sessions

async fn sessions(global: &GlobalArgs, json: bool) -> anyhow::Result<Code> {
    let OpenedBackend { backend, .. } = open(global).await?;
    let out = match invoke(&*backend, "agent.sessions", json!({})).await {
        Ok(out) => out,
        Err(e) => {
            eprintln!("error: {}", e.message);
            return Ok(code_for(e.code));
        }
    };
    if json {
        println!("{}", to_json(&out, stdout_is_tty())?);
        return Ok(Code::OK);
    }
    let list: Vec<SessionSummary> = serde_json::from_value(out["sessions"].clone())
        .context("unexpected agent.sessions output")?;
    if list.is_empty() {
        println!("no sessions yet: start one with `dispatch agent \"...\"`");
        return Ok(Code::OK);
    }
    let now = now_ms();
    let id_w = list.iter().map(|s| s.id.len()).max().unwrap_or(2).max(2);
    println!(
        "{:<id_w$}  {:<8}  {:>5}  {:>9}  TITLE",
        "ID", "UPDATED", "TURNS", "TOKENS"
    );
    for s in &list {
        println!(
            "{:<id_w$}  {:<8}  {:>5}  {:>9}  {}",
            s.id,
            ago(now, s.updated_ms),
            s.turns,
            s.usage.input_tokens + s.usage.output_tokens,
            shorten(&s.title, 60)
        );
    }
    Ok(Code::OK)
}

async fn show_session(global: &GlobalArgs, args: &ShowArgs) -> anyhow::Result<Code> {
    let OpenedBackend { backend, .. } = open(global).await?;
    let out = match invoke(&*backend, "agent.session", json!({ "session": args.id })).await {
        Ok(out) => out,
        Err(e) => {
            eprintln!("error: {}", e.message);
            return Ok(code_for(e.code));
        }
    };
    if args.json {
        println!("{}", to_json(&out, stdout_is_tty())?);
        return Ok(Code::OK);
    }
    let view: SessionView =
        serde_json::from_value(out).context("unexpected agent.session output")?;
    let mut o = anstream::stdout();
    let (d, b) = (dim(), anstyle::Style::new().bold());
    writeln!(
        o,
        "{b}{}{b:#} {d}· {} · {} turns · {} in / {} out tokens{d:#}",
        view.summary.title,
        view.summary.provider,
        view.summary.turns,
        view.summary.usage.input_tokens,
        view.summary.usage.output_tokens
    )?;
    for entry in &view.entries {
        match entry {
            ViewEntry::User { text, .. } => {
                writeln!(o)?;
                for (i, line) in text.lines().enumerate() {
                    writeln!(o, "{b}{}{b:#}{line}", if i == 0 { "> " } else { "  " })?;
                }
            }
            ViewEntry::Assistant {
                text,
                thinking,
                tool_calls,
                stop_reason,
                ..
            } => {
                for t in thinking {
                    writeln!(o, "{d}{}{d:#}", t.trim_end())?;
                }
                if !text.trim().is_empty() {
                    writeln!(o, "{}", text.trim_end())?;
                }
                for call in tool_calls {
                    let c = style(AnsiColor::Cyan);
                    writeln!(
                        o,
                        "{c}→ {}{c:#} {}",
                        call.action,
                        short_json(&call.input, 100)
                    )?;
                }
                if !matches!(stop_reason.as_str(), "end_turn" | "tool_use") {
                    let y = style(AnsiColor::Yellow);
                    writeln!(o, "{y}[{stop_reason}]{y:#}")?;
                }
            }
            ViewEntry::ToolResult { ok, summary, .. } => {
                let (mark, color) = if *ok {
                    ("✓", AnsiColor::Green)
                } else {
                    ("✗", AnsiColor::Red)
                };
                let s = style(color);
                writeln!(o, "{s}{mark}{s:#} {}", shorten(summary, 160))?;
            }
            ViewEntry::RunEnd {
                stop_reason, error, ..
            } => {
                if let Some(error) = error {
                    let r = style(AnsiColor::Red);
                    writeln!(o, "{r}[{stop_reason}: {error}]{r:#}")?;
                }
            }
        }
    }
    Ok(Code::OK)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// `12s ago`-style age, compact: `12s`, `5m`, `3h`, `2d`.
pub fn ago(now_ms: u64, then_ms: u64) -> String {
    let secs = now_ms.saturating_sub(then_ms) / 1000;
    match secs {
        0..60 => format!("{secs}s ago"),
        60..3600 => format!("{}m ago", secs / 60),
        3600..86_400 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages() {
        assert_eq!(ago(10_000, 5_000), "5s ago");
        assert_eq!(ago(3_600_000, 0), "1h ago");
        assert_eq!(ago(0, 10), "0s ago");
    }

    #[test]
    fn login_writes_the_key_the_agent_reads() {
        assert_eq!(
            key_input(ProviderArg::Anthropic),
            json!({"workspace_id": "providers", "environment": "api-key", "name": "anthropic"})
        );
        assert_eq!(key_input(ProviderArg::Openai)["name"], "openai");
    }
}
