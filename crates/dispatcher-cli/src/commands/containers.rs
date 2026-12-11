//! `dispatch containers ls|inspect|start|stop|restart|rm|logs|stats|exec|run|engines`
//! (ARCHITECTURE.md §8e): the `container.*` actions from a terminal.
//!
//! Exit codes: 0 ok; 2 for `invalid_input`/`not_found` (unknown container,
//! engine, bad flags); 1 for anything else (engine unreachable, conflict);
//! 130 for Ctrl-C during `logs -f`. `exec` exits with the command's own
//! exit code, like `docker exec`.

use std::collections::BTreeMap;
use std::io::Write;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::{Args, Subcommand};
use dispatcher_core::action::{ActionError, ErrorCode, Invocation, JobId, JobState};
use dispatcher_core::events::{ContainerLogLine, Event};
use dispatcher_protocol::Backend;
use futures::{FutureExt, StreamExt};
use serde_json::{Value, json};

use crate::cli::GlobalArgs;
use crate::commands::{block_on, caller, code_for, invoke, open, stdout_is_tty, to_json};
use crate::exit::{Code, Exit};

#[derive(Debug, Args)]
pub struct ContainersArgs {
    /// The engine to use (see `dispatch containers engines`); the default
    /// one if omitted.
    #[arg(long, global = true, value_name = "NAME")]
    pub engine: Option<String>,
    #[command(subcommand)]
    pub command: ContainersCommand,
}

#[derive(Debug, Subcommand)]
pub enum ContainersCommand {
    /// List containers (running only unless -a).
    #[command(alias = "ps", alias = "list")]
    Ls(LsArgs),
    /// Print a container's inspect JSON (credentials masked).
    Inspect {
        /// Container id, prefix or name.
        container: String,
        /// Print the whole action output (engine, id, state, container).
        #[arg(long)]
        json: bool,
    },
    /// Start containers.
    Start(ChangeArgs),
    /// Stop containers (SIGTERM, then SIGKILL after --time).
    Stop(ChangeArgs),
    /// Restart containers.
    Restart(ChangeArgs),
    /// Remove containers.
    #[command(alias = "remove")]
    Rm(RmArgs),
    /// Print a container's logs; -f follows them until Ctrl-C or the
    /// container stops.
    Logs(LogsArgs),
    /// One resource sample per container (all running ones if none named).
    Stats(StatsArgs),
    /// Run a command in a running container (no TTY, no stdin).
    Exec(ExecArgs),
    /// Create and start a detached container from an image.
    Run(RunArgs),
    /// List the container engines on this machine.
    Engines {
        /// Discover engines again.
        #[arg(long)]
        refresh: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
pub struct LsArgs {
    /// Include stopped containers.
    #[arg(short, long)]
    pub all: bool,
    /// Only names containing this.
    #[arg(long)]
    pub name: Option<String>,
    /// Only containers with this label (`key` or `key=value`); repeatable.
    #[arg(long, value_name = "LABEL")]
    pub label: Vec<String>,
    /// Only containers in this state (running, exited, ...).
    #[arg(long)]
    pub status: Option<String>,
    /// Only containers of this compose project.
    #[arg(long, value_name = "PROJECT")]
    pub project: Option<String>,
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct ChangeArgs {
    /// Container ids, prefixes or names.
    #[arg(required = true)]
    pub containers: Vec<String>,
    /// Seconds to wait before killing (stop, restart).
    #[arg(short, long, value_name = "SECS")]
    pub time: Option<u32>,
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct RmArgs {
    /// Container ids, prefixes or names.
    #[arg(required = true)]
    pub containers: Vec<String>,
    /// Remove running containers too (kills them first).
    #[arg(short, long)]
    pub force: bool,
    /// Also remove anonymous volumes.
    #[arg(long)]
    pub volumes: bool,
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct LogsArgs {
    /// Container id, prefix or name.
    pub container: String,
    /// Keep printing new lines until Ctrl-C or the container stops.
    #[arg(short, long)]
    pub follow: bool,
    /// Lines from the end to start with (`all` for up to 10000).
    #[arg(short = 'n', long, default_value = "200")]
    pub tail: String,
    /// Only lines after this: Unix seconds or a duration ago (30s, 10m, 2h).
    #[arg(long)]
    pub since: Option<String>,
    /// Show the engine's timestamps.
    #[arg(short, long)]
    pub timestamps: bool,
    /// Print JSON (the action output; with -f, one line object per line).
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct StatsArgs {
    /// Container ids, prefixes or names; every running one if omitted.
    pub containers: Vec<String>,
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct ExecArgs {
    /// Container id, prefix or name.
    pub container: String,
    /// The command and its arguments (put `--` before them).
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    pub command: Vec<String>,
    /// Environment variable `KEY=VALUE`; repeatable.
    #[arg(short, long = "env", value_name = "KEY=VALUE")]
    pub env: Vec<String>,
    /// Working directory inside the container.
    #[arg(short, long)]
    pub workdir: Option<String>,
    /// User (`name`, `uid`, `user:group`).
    #[arg(short, long)]
    pub user: Option<String>,
    /// Give up after this many seconds (default 60).
    #[arg(long, value_name = "SECS")]
    pub timeout: Option<u64>,
    /// Print the result as JSON instead of the output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// Image reference (`:latest` if no tag).
    pub image: String,
    /// Overrides the image's command (put `--` before it).
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub command: Vec<String>,
    /// Container name.
    #[arg(long)]
    pub name: Option<String>,
    /// Publish a port: `8080:80`, `127.0.0.1:5432:5432`, `53:53/udp`.
    #[arg(short, long = "publish", value_name = "PORTS")]
    pub publish: Vec<String>,
    /// Environment variable `KEY=VALUE`; repeatable.
    #[arg(short, long = "env", value_name = "KEY=VALUE")]
    pub env: Vec<String>,
    /// Label `KEY=VALUE`; repeatable.
    #[arg(short, long = "label", value_name = "KEY=VALUE")]
    pub label: Vec<String>,
    /// Remove the container when it exits.
    #[arg(long)]
    pub rm: bool,
    /// When to pull the image: missing, always, never.
    #[arg(long, default_value = "missing")]
    pub pull: String,
    #[arg(long)]
    pub json: bool,
}

pub fn run(global: &GlobalArgs, args: &ContainersArgs) -> anyhow::Result<Code> {
    block_on(global, containers(global, args))
}

/// Prints an action error readably on stderr; returns its exit code.
pub(crate) fn report(error: &ActionError) -> Code {
    eprintln!("error: {}", error.message);
    if error.code == ErrorCode::Transport
        && let Some(details) = &error.details
        && details["kind"] == "no_engine"
    {
        eprintln!(
            "hint: `dispatch containers engines` lists what was found; set DOCKER_HOST or \
             add an engine to containers.toml"
        );
    }
    code_for(error.code)
}

/// Adds `engine` to an action input when set.
pub(crate) fn with_engine(mut input: Value, engine: Option<&str>) -> Value {
    if let Some(engine) = engine {
        input["engine"] = json!(engine);
    }
    input
}

/// Parses repeated `KEY=VALUE` flags.
pub(crate) fn key_values(flag: &str, items: &[String]) -> anyhow::Result<BTreeMap<String, String>> {
    items
        .iter()
        .map(|item| match item.split_once('=') {
            Some((k, v)) if !k.is_empty() => Ok((k.to_owned(), v.to_owned())),
            _ => Err(Exit::usage(format!("{flag} expects KEY=VALUE, got {item:?}")).into()),
        })
        .collect()
}

async fn containers(global: &GlobalArgs, args: &ContainersArgs) -> anyhow::Result<Code> {
    let opened = open(global).await?;
    let backend = &*opened.backend;
    let engine = args.engine.as_deref();
    match &args.command {
        ContainersCommand::Ls(ls) => list(backend, engine, ls).await,
        ContainersCommand::Inspect { container, json } => {
            let input = with_engine(json!({ "container": container }), engine);
            match invoke(backend, "container.inspect", input).await {
                Ok(out) => {
                    let shown = if *json { &out } else { &out["container"] };
                    println!("{}", to_json(shown, true)?);
                    Ok(Code::OK)
                }
                Err(e) => Ok(report(&e)),
            }
        }
        ContainersCommand::Start(a) => change(backend, engine, "container.start", a).await,
        ContainersCommand::Stop(a) => change(backend, engine, "container.stop", a).await,
        ContainersCommand::Restart(a) => change(backend, engine, "container.restart", a).await,
        ContainersCommand::Rm(rm) => remove(backend, engine, rm).await,
        ContainersCommand::Logs(logs) => self::logs(backend, engine, logs).await,
        ContainersCommand::Stats(stats) => self::stats(backend, engine, stats).await,
        ContainersCommand::Exec(exec) => self::exec(backend, engine, exec).await,
        ContainersCommand::Run(run) => self::run_container(backend, engine, run).await,
        ContainersCommand::Engines { refresh, json } => engines(backend, *refresh, *json).await,
    }
}

/// Columns padded to their widest cell; the last one isn't padded.
pub(crate) fn table(header: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = header.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    let line = |cells: Vec<String>| {
        let last = cells.len().saturating_sub(1);
        let mut out = String::new();
        for (i, cell) in cells.into_iter().enumerate() {
            if i == last {
                out.push_str(&cell);
            } else {
                let pad = widths[i] - cell.chars().count();
                out.push_str(&cell);
                out.push_str(&" ".repeat(pad + 2));
            }
        }
        out.trim_end().to_owned() + "\n"
    };
    let mut out = line(header.iter().map(|h| (*h).to_owned()).collect());
    for row in rows {
        out.push_str(&line(row.clone()));
    }
    out
}

/// `1.2 MB`, decimal units like docker.
pub(crate) fn bytes(n: f64) -> String {
    const UNITS: [&str; 5] = ["B", "kB", "MB", "GB", "TB"];
    let mut value = n;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// `3 hours ago` for Unix seconds.
pub(crate) fn ago(unix_s: i64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    let secs = (now - unix_s).max(0);
    let (n, unit) = match secs {
        s if s < 60 => return "just now".to_owned(),
        s if s < 3600 => (s / 60, "minute"),
        s if s < 86_400 => (s / 3600, "hour"),
        s if s < 86_400 * 30 => (s / 86_400, "day"),
        s if s < 86_400 * 365 => (s / (86_400 * 30), "month"),
        s => (s / (86_400 * 365), "year"),
    };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

fn str_of(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_owned()
}

fn ports(container: &Value) -> String {
    container["ports"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| {
            let proto = p["protocol"].as_str().unwrap_or("tcp");
            match p["public"].as_u64() {
                Some(public) => {
                    let ip = p["ip"].as_str().unwrap_or("");
                    let ip = if ip.is_empty() || ip == "0.0.0.0" || ip == "::" {
                        String::new()
                    } else {
                        format!("{ip}:")
                    };
                    format!("{ip}{public}->{}/{proto}", p["private"])
                }
                None => format!("{}/{proto}", p["private"]),
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

async fn list(backend: &dyn Backend, engine: Option<&str>, args: &LsArgs) -> anyhow::Result<Code> {
    let mut labels = args.label.clone();
    if let Some(project) = &args.project {
        labels.push(format!("com.docker.compose.project={project}"));
    }
    let input = with_engine(
        json!({ "all": args.all, "name": args.name, "label": labels, "status": args.status }),
        engine,
    );
    let out = match invoke(backend, "container.list", input).await {
        Ok(out) => out,
        Err(e) => return Ok(report(&e)),
    };
    if args.json {
        println!("{}", to_json(&out, stdout_is_tty())?);
        return Ok(Code::OK);
    }
    let rows: Vec<Vec<String>> = out["containers"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| {
            let id = str_of(&c["id"]);
            vec![
                id.chars().take(12).collect(),
                str_of(&c["name"]),
                str_of(&c["image"]),
                str_of(&c["state"]),
                str_of(&c["status"]),
                ports(c),
            ]
        })
        .collect();
    if rows.is_empty() {
        eprintln!(
            "no {}containers on {}",
            if args.all { "" } else { "running " },
            str_of(&out["engine"])
        );
        return Ok(Code::OK);
    }
    print!(
        "{}",
        table(
            &["CONTAINER ID", "NAME", "IMAGE", "STATE", "STATUS", "PORTS"],
            &rows
        )
    );
    Ok(Code::OK)
}

/// The worse of two exit codes (usage errors win, like `run`).
fn worse(a: Code, b: Code) -> Code {
    if a == Code::USAGE || b == Code::USAGE {
        Code::USAGE
    } else if a == Code::OK {
        b
    } else {
        a
    }
}

async fn change(
    backend: &dyn Backend,
    engine: Option<&str>,
    action: &str,
    args: &ChangeArgs,
) -> anyhow::Result<Code> {
    let mut code = Code::OK;
    let mut outputs = Vec::new();
    for container in &args.containers {
        let mut input = json!({ "container": container });
        if let Some(t) = args.time {
            input["timeout_s"] = json!(t);
        }
        match invoke(backend, action, with_engine(input, engine)).await {
            Ok(out) => {
                if !args.json {
                    let already = if out["changed"] == false {
                        " (no change)"
                    } else {
                        ""
                    };
                    println!(
                        "{}  {}{already}",
                        str_of(&out["name"]),
                        str_of(&out["state"])
                    );
                }
                outputs.push(out);
            }
            Err(e) => code = worse(code, report(&e)),
        }
    }
    if args.json {
        println!("{}", to_json(&outputs, stdout_is_tty())?);
    }
    Ok(code)
}

async fn remove(
    backend: &dyn Backend,
    engine: Option<&str>,
    args: &RmArgs,
) -> anyhow::Result<Code> {
    let mut code = Code::OK;
    let mut outputs = Vec::new();
    for container in &args.containers {
        // Typing `rm` is the confirmation.
        let input = json!({
            "container": container,
            "confirm": true,
            "force": args.force,
            "volumes": args.volumes,
        });
        match invoke(backend, "container.remove", with_engine(input, engine)).await {
            Ok(out) => {
                if !args.json {
                    println!("{}", str_of(&out["name"]));
                }
                outputs.push(out);
            }
            Err(e) => code = worse(code, report(&e)),
        }
    }
    if args.json {
        println!("{}", to_json(&outputs, stdout_is_tty())?);
    }
    Ok(code)
}

fn print_line(line: &ContainerLogLine, timestamps: bool, json: bool) {
    let text = match (&line.ts, timestamps) {
        (Some(ts), true) => format!("{ts} {}", line.text),
        _ => line.text.clone(),
    };
    if json {
        if let Ok(s) = serde_json::to_string(line) {
            println!("{s}");
        }
    } else if line.stream == "stderr" {
        eprintln!("{text}");
    } else {
        println!("{text}");
    }
}

/// How a followed job ended.
pub(crate) enum Followed {
    Done(Result<Value, ActionError>),
    Interrupted,
}

/// Starts `invocation` as a job, hands every event to `on_event` until the
/// job finishes (or Ctrl-C, which cancels it), and returns its result.
pub(crate) async fn follow_job(
    backend: &dyn Backend,
    invocation: Invocation,
    mut on_event: impl FnMut(&JobId, &Event),
) -> anyhow::Result<Followed> {
    let mut events = backend
        .subscribe()
        .await
        .map_err(|e| anyhow::anyhow!("cannot subscribe to events: {e}"))?;
    let job = match backend.spawn_job(invocation).await {
        Ok(job) => job,
        Err(e) => return Ok(Followed::Done(Err(e))),
    };
    let mut poll = tokio::time::interval(Duration::from_millis(500));
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    loop {
        tokio::select! {
            biased;
            _ = &mut ctrl_c => {
                let _ = backend.cancel_job(job.clone()).await;
                return Ok(Followed::Interrupted);
            }
            event = events.next() => {
                let Some(event) = event else {
                    anyhow::bail!("lost the connection to the daemon");
                };
                let Ok(event) = event else { continue };
                if let Event::JobFinished { job_id, .. } = &event
                    && *job_id == job
                {
                    return Ok(Followed::Done(job_result(backend, &job).await));
                }
                on_event(&job, &event);
            }
            _ = poll.tick() => {
                // In case JobFinished was dropped (lag).
                if let Ok(Some(j)) = backend.job(job.clone()).await
                    && j.state.is_finished()
                {
                    while let Some(Some(Ok(event))) = events.next().now_or_never() {
                        on_event(&job, &event);
                    }
                    return Ok(Followed::Done(job_result(backend, &job).await));
                }
            }
        }
    }
}

async fn job_result(backend: &dyn Backend, job: &JobId) -> Result<Value, ActionError> {
    match backend.job(job.clone()).await? {
        Some(j) => match j.state {
            JobState::Succeeded(value) => Ok(value),
            JobState::Failed(error) => Err(error),
            JobState::Cancelled => Err(ActionError::cancelled("cancelled")),
            _ => Err(ActionError::internal("the job is still running")),
        },
        None => Err(ActionError::internal(format!("job {job} disappeared"))),
    }
}

async fn logs(
    backend: &dyn Backend,
    engine: Option<&str>,
    args: &LogsArgs,
) -> anyhow::Result<Code> {
    let tail: u64 = if args.tail == "all" {
        10_000
    } else {
        args.tail.parse().map_err(|_| {
            Exit::usage(format!(
                "--tail expects a number or `all`, got {:?}",
                args.tail
            ))
        })?
    };
    let input = with_engine(
        json!({
            "container": args.container,
            "tail": tail,
            "since": args.since,
            "timestamps": args.timestamps,
            "follow": args.follow,
            "max_lines": tail.clamp(1, 10_000),
        }),
        engine,
    );
    if !args.follow {
        return match invoke(backend, "container.logs", input).await {
            Ok(out) if args.json => {
                println!("{}", to_json(&out, stdout_is_tty())?);
                Ok(Code::OK)
            }
            Ok(out) => {
                let lines: Vec<ContainerLogLine> =
                    serde_json::from_value(out["lines"].clone()).unwrap_or_default();
                for line in &lines {
                    print_line(line, args.timestamps, false);
                }
                Ok(Code::OK)
            }
            Err(e) => Ok(report(&e)),
        };
    }
    let invocation = Invocation::new("container.logs", input, caller());
    let followed = follow_job(backend, invocation, |job, event| {
        if let Event::ContainerLog { job_id, lines, .. } = event
            && job_id.as_ref() == Some(job)
        {
            for line in lines {
                print_line(line, args.timestamps, args.json);
            }
            let _ = std::io::stdout().flush();
        }
    })
    .await?;
    match followed {
        Followed::Interrupted => Ok(Code::INTERRUPTED),
        Followed::Done(Ok(_)) => Ok(Code::OK),
        Followed::Done(Err(e)) => Ok(report(&e)),
    }
}

fn percent(v: &Value) -> String {
    format!("{:.2}%", v.as_f64().unwrap_or(0.0))
}

fn num(v: &Value) -> f64 {
    v.as_f64().unwrap_or(0.0)
}

async fn stats(
    backend: &dyn Backend,
    engine: Option<&str>,
    args: &StatsArgs,
) -> anyhow::Result<Code> {
    let mut samples: Vec<Value> = Vec::new();
    let mut code = Code::OK;
    let inputs: Vec<Value> = if args.containers.is_empty() {
        vec![json!({})]
    } else {
        args.containers
            .iter()
            .map(|c| json!({ "container": c }))
            .collect()
    };
    for input in inputs {
        match invoke(backend, "container.stats", with_engine(input, engine)).await {
            Ok(out) => samples.extend(out["stats"].as_array().cloned().unwrap_or_default()),
            Err(e) => code = worse(code, report(&e)),
        }
    }
    if args.json {
        println!("{}", to_json(&samples, stdout_is_tty())?);
        return Ok(code);
    }
    let rows: Vec<Vec<String>> = samples
        .iter()
        .map(|s| {
            vec![
                str_of(&s["name"]),
                percent(&s["cpu_percent"]),
                format!(
                    "{} / {}",
                    bytes(num(&s["memory_usage"])),
                    bytes(num(&s["memory_limit"]))
                ),
                percent(&s["memory_percent"]),
                format!(
                    "{} / {}",
                    bytes(num(&s["net_rx_bytes"])),
                    bytes(num(&s["net_tx_bytes"]))
                ),
                format!(
                    "{} / {}",
                    bytes(num(&s["block_read_bytes"])),
                    bytes(num(&s["block_write_bytes"]))
                ),
                s["pids"].to_string(),
            ]
        })
        .collect();
    if !rows.is_empty() {
        print!(
            "{}",
            table(
                &[
                    "NAME",
                    "CPU %",
                    "MEM USAGE / LIMIT",
                    "MEM %",
                    "NET I/O",
                    "BLOCK I/O",
                    "PIDS"
                ],
                &rows
            )
        );
    } else if code == Code::OK {
        eprintln!("no running containers");
    }
    Ok(code)
}

async fn exec(
    backend: &dyn Backend,
    engine: Option<&str>,
    args: &ExecArgs,
) -> anyhow::Result<Code> {
    let env = key_values("--env", &args.env)?;
    let mut input = json!({
        "container": args.container,
        "command": args.command,
        "env": env,
        "workdir": args.workdir,
        "user": args.user,
    });
    if let Some(secs) = args.timeout {
        input["timeout_ms"] = json!(secs.saturating_mul(1000));
    }
    let out = match invoke(backend, "container.exec", with_engine(input, engine)).await {
        Ok(out) => out,
        Err(e) => return Ok(report(&e)),
    };
    if args.json {
        println!("{}", to_json(&out, stdout_is_tty())?);
    } else {
        print!("{}", str_of(&out["stdout"]));
        eprint!("{}", str_of(&out["stderr"]));
        let _ = std::io::stdout().flush();
        if out["truncated"] == true {
            eprintln!("(output truncated)");
        }
    }
    Ok(match out["exit_code"].as_i64() {
        Some(code) => Code(u8::try_from(code.clamp(0, 255)).unwrap_or(1)),
        None => Code::FAILED,
    })
}

async fn run_container(
    backend: &dyn Backend,
    engine: Option<&str>,
    args: &RunArgs,
) -> anyhow::Result<Code> {
    if !matches!(args.pull.as_str(), "missing" | "always" | "never") {
        return Err(Exit::usage(format!(
            "--pull must be missing, always or never, not {:?}",
            args.pull
        ))
        .into());
    }
    let input = json!({
        "image": args.image,
        "name": args.name,
        "command": (!args.command.is_empty()).then_some(&args.command),
        "env": key_values("--env", &args.env)?,
        "labels": key_values("--label", &args.label)?,
        "ports": args.publish,
        "auto_remove": args.rm,
        "pull": args.pull,
    });
    match invoke(backend, "container.run", with_engine(input, engine)).await {
        Ok(out) => {
            if args.json {
                println!("{}", to_json(&out, stdout_is_tty())?);
            } else {
                for warning in out["warnings"].as_array().into_iter().flatten() {
                    eprintln!("warning: {}", str_of(warning));
                }
                println!("{}", str_of(&out["id"]));
            }
            Ok(Code::OK)
        }
        Err(e) => Ok(report(&e)),
    }
}

async fn engines(backend: &dyn Backend, refresh: bool, json: bool) -> anyhow::Result<Code> {
    let out = match invoke(backend, "container.engines", json!({ "refresh": refresh })).await {
        Ok(out) => out,
        Err(e) => return Ok(report(&e)),
    };
    if json {
        println!("{}", to_json(&out, stdout_is_tty())?);
        return Ok(Code::OK);
    }
    if let Some(error) = out["config_error"].as_str() {
        eprintln!("warning: {error}");
    }
    let rows: Vec<Vec<String>> = out["engines"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| {
            let mut name = str_of(&e["name"]);
            if e["is_default"] == true {
                name.push_str(" *");
            }
            let status = if e["reachable"] == true {
                format!(
                    "up {}",
                    e["version"]["version"].as_str().unwrap_or_default()
                )
            } else {
                format!("down: {}", e["error"].as_str().unwrap_or("unreachable"))
            };
            vec![
                name,
                e["kind"].as_str().unwrap_or("?").to_owned(),
                str_of(&e["source"]),
                str_of(&e["host"]),
                status,
            ]
        })
        .collect();
    if rows.is_empty() {
        eprintln!(
            "no container engines found (start Docker Desktop, OrbStack, colima or Podman, \
             set DOCKER_HOST, or add one to {})",
            out["config_path"].as_str().unwrap_or("containers.toml")
        );
        return Ok(Code::OK);
    }
    print!(
        "{}",
        table(&["NAME", "KIND", "SOURCE", "HOST", "STATUS"], &rows)
    );
    if out["default"].is_string() {
        eprintln!("* default engine");
    }
    Ok(Code::OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_is_consistent() {
        use clap::CommandFactory;
        crate::cli::Cli::command().debug_assert();
    }

    #[test]
    fn formats() {
        assert_eq!(bytes(999.0), "999 B");
        assert_eq!(bytes(1_234_567.0), "1.2 MB");
        assert_eq!(
            table(&["A", "BB"], &[vec!["xxx".into(), "y".into()]]),
            "A    BB\nxxx  y\n"
        );
        assert_eq!(worse(Code::OK, Code::FAILED), Code::FAILED);
        assert_eq!(worse(Code::FAILED, Code::USAGE), Code::USAGE);
        assert!(key_values("--env", &["A=1".into(), "B=".into()]).is_ok());
        assert!(key_values("--env", &["=1".into()]).is_err());
        assert!(ago(0).ends_with("years ago"));
    }
}
