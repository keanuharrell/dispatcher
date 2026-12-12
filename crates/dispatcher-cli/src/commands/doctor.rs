//! `dispatch doctor [URL]`: why can't Dispatcher reach this? Runs
//! `network.diagnose` (proxy, DNS, TCP, TLS with the server's chain, a
//! HEAD request) with the environment's `[network]` settings and prints
//! each step with a plain-words hint (ARCHITECTURE.md §6, "Networks at
//! work"). Without a URL it checks only the configuration.
//!
//! When a daemon sends, its proxy variables are the ones it was started
//! with; the command compares them with this shell's and says so.

use std::path::PathBuf;

use anstyle::{AnsiColor, Style};
use anyhow::Context;
use clap::Args;
use dispatcher_core::find_root;
use dispatcher_core::network::{CheckStatus, Diagnosis, proxy_env_vars};
use serde_json::{Map, Value, json};

use crate::cli::GlobalArgs;
use crate::commands::oneoff::normalize_url;
use crate::commands::run::parse_var;
use crate::commands::{block_on, code_for, invoke, open, open_workspace, to_json, workspace_root};
use crate::exit::Code;

pub const DOCTOR_ABOUT: &str = "\
Check why a URL can't be reached, step by step, and what to do about it.

Runs the same proxy decision, trust store and client certificate as a real
send: which proxy applies (HTTPS_PROXY/NO_PROXY, the OS settings, the
environment's [network] proxy), DNS, TCP (or the proxy's CONNECT), the TLS
handshake with the server's certificate chain, then a HEAD request. A
failure comes with the likely cause in plain words: an unknown certificate
authority (install your company's root CA), a refused connection or a host
that doesn't resolve (is the VPN on?), a proxy asking for credentials, a
server wanting a client certificate.

Without a URL, only the configuration is checked: proxy variables, macOS
proxy settings Dispatcher can't use (PAC files), the environment's ca_file
and client certificate.

Exit codes: 0 every check passed (warnings allowed), 1 a check failed,
2 usage error.";

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// The URL to check. `localhost:3000` and `:3000` mean http://, other
    /// hosts https://. May contain {{variables}}. Omit it to check only the
    /// configuration.
    #[arg(value_name = "URL")]
    pub url: Option<String>,
    /// The environment whose [network] settings and variables apply.
    /// Default: the workspace's default environment.
    #[arg(short, long, value_name = "ENV")]
    pub env: Option<String>,
    /// The workspace (or a directory inside it). Default: the one around
    /// the current directory, if any.
    #[arg(short, long, value_name = "DIR")]
    pub workspace: Option<PathBuf>,
    /// A variable for {{name}} in the URL. Repeatable.
    #[arg(long = "var", value_name = "NAME=VALUE", value_parser = parse_var)]
    pub vars: Vec<(String, String)>,
    /// Time limit for each step, in seconds.
    #[arg(long, value_name = "SECS", default_value_t = 10)]
    pub timeout: u64,
    /// Print network.diagnose's JSON report.
    #[arg(long)]
    pub json: bool,
}

pub fn run(global: &GlobalArgs, args: &DoctorArgs) -> anyhow::Result<Code> {
    block_on(global, run_async(global, args))
}

async fn run_async(global: &GlobalArgs, args: &DoctorArgs) -> anyhow::Result<Code> {
    let cwd = std::env::current_dir()?;
    let root = match &args.workspace {
        Some(dir) => Some(workspace_root(Some(dir), &cwd)?),
        None => find_root(&cwd),
    };
    let opened = open(global).await?;
    let daemon = opened.kind.is_daemon();
    let backend = opened.backend;
    let mut input = json!({ "timeout_ms": args.timeout.saturating_mul(1000).max(1) });
    if let Some(url) = &args.url {
        input["url"] = json!(normalize_url(url));
    }
    if let Some(root) = &root {
        let ws = open_workspace(&*backend, root).await?;
        input["workspace"] = json!(ws.workspace.root);
        if let Some(env) = &args.env {
            input["env"] = json!(env);
        }
    } else if let Some(env) = &args.env {
        return Err(crate::exit::Exit::usage(format!(
            "--env {env} needs a workspace, and there is none here (no dispatcher.toml); \
             pass --workspace DIR"
        ))
        .into());
    }
    let vars: Map<String, Value> = args
        .vars
        .iter()
        .map(|(k, v)| (k.clone(), json!(v)))
        .collect();
    if !vars.is_empty() {
        input["vars"] = Value::Object(vars);
    }
    let report = match invoke(&*backend, "network.diagnose", input).await {
        Ok(out) => serde_json::from_value::<Diagnosis>(out)
            .context("unexpected network.diagnose output")?,
        Err(e) => {
            if args.json {
                println!("{}", to_json(&e, true)?);
            }
            eprintln!("error: {}", e.message);
            return Ok(code_for(e.code));
        }
    };
    let code = if report.ok { Code::OK } else { Code::FAILED };
    if args.json {
        println!("{}", to_json(&report, true)?);
        return Ok(code);
    }
    print!(
        "{}",
        render(&report, daemon_note(daemon, &report).as_deref(), color())
    );
    Ok(code)
}

/// When a daemon ran the checks with other proxy variables than this
/// shell's: what to do.
fn daemon_note(daemon: bool, report: &Diagnosis) -> Option<String> {
    if !daemon {
        return None;
    }
    let mine = proxy_env_vars();
    if mine == report.proxy_env {
        return None;
    }
    let names = |vars: &[dispatcher_core::network::ProxyEnvVar]| {
        if vars.is_empty() {
            "none".to_owned()
        } else {
            vars.iter()
                .map(|v| v.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        }
    };
    Some(format!(
        "the daemon was started with other proxy variables ({}) than this shell ({}); requests \
         go out with the daemon's. Restart it to pick up yours: `dispatch daemon stop` (the next \
         command starts it again), or set the proxy in the environment's [network].",
        names(&report.proxy_env),
        names(&mine)
    ))
}

fn color() -> bool {
    use std::io::IsTerminal;
    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

/// The report as text: one line per check, hints indented under it.
fn render(report: &Diagnosis, note: Option<&str>, color: bool) -> String {
    let paint = |style: Style, text: &str| {
        if color {
            format!("{}{text}{}", style.render(), style.render_reset())
        } else {
            text.to_owned()
        }
    };
    let mut out = String::new();
    match &report.url {
        Some(url) => out.push_str(&format!("Checking {url}")),
        None => out.push_str("Checking the network configuration"),
    }
    if let Some(env) = &report.environment {
        out.push_str(&format!(" (environment {env})"));
    }
    out.push_str("\n\n");
    let width = report
        .checks
        .iter()
        .map(|c| c.name.len())
        .max()
        .unwrap_or(0);
    for check in &report.checks {
        let (label, style) = match check.status {
            CheckStatus::Ok => ("ok  ", Style::new().fg_color(Some(AnsiColor::Green.into()))),
            CheckStatus::Warn => (
                "warn",
                Style::new().fg_color(Some(AnsiColor::Yellow.into())),
            ),
            CheckStatus::Fail => (
                "FAIL",
                Style::new().fg_color(Some(AnsiColor::Red.into())).bold(),
            ),
            CheckStatus::Skipped => ("skip", Style::new().dimmed()),
        };
        let ms = check
            .ms
            .map(|ms| format!(" ({} ms)", ms.round()))
            .unwrap_or_default();
        out.push_str(&format!(
            "  {}  {:width$}  {}{ms}\n",
            paint(style, label),
            check.name,
            check.summary
        ));
        if let Some(hint) = &check.hint {
            out.push_str(&format!("        {:width$}  → {hint}\n", ""));
        }
        if check.name == "tls" && !report.chain.is_empty() {
            for (i, cert) in report.chain.iter().enumerate() {
                out.push_str(&format!(
                    "        {:width$}  {}. {}  (issued by {}; valid {} to {})\n",
                    "",
                    i + 1,
                    cert.subject,
                    cert.issuer,
                    cert.not_before.get(..10).unwrap_or(&cert.not_before),
                    cert.not_after.get(..10).unwrap_or(&cert.not_after),
                ));
            }
        }
    }
    if !report.proxy_env.is_empty() {
        out.push_str("\nProxy variables:\n");
        for var in &report.proxy_env {
            out.push_str(&format!("  {}={}\n", var.name, var.value));
        }
    }
    if let Some(note) = note {
        out.push_str(&format!(
            "\n{} {note}\n",
            paint(Style::new().bold(), "Note:")
        ));
    }
    out.push('\n');
    out.push_str(if report.ok {
        "No problems found.\n"
    } else {
        "Something failed; see the hints above, or https://dispatche.rs/guides/work/\n"
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use dispatcher_core::network::{CertificateSummary, DiagnosisCheck, ProxyEnvVar};

    #[test]
    fn renders_checks_hints_and_chain() {
        let mut report = Diagnosis {
            url: Some("https://api.corp.test/".into()),
            environment: Some("work".into()),
            ..Diagnosis::default()
        };
        report
            .push(DiagnosisCheck::new("dns", CheckStatus::Ok, "api.corp.test → 10.0.0.1").ms(3.2));
        report.push(
            DiagnosisCheck::new(
                "tls",
                CheckStatus::Fail,
                "certificate signed by an unknown authority",
            )
            .hint("Is your company's root CA installed?"),
        );
        report.chain = vec![CertificateSummary {
            subject: "CN=api.corp.test".into(),
            issuer: "CN=Corp Root".into(),
            not_before: "2026-01-01T00:00:00Z".into(),
            not_after: "2027-01-01T00:00:00Z".into(),
        }];
        report.proxy_env = vec![ProxyEnvVar {
            name: "HTTPS_PROXY".into(),
            value: "http://me:••••@proxy:3128".into(),
        }];
        let text = render(&report, Some("restart the daemon"), false);
        assert!(
            text.starts_with("Checking https://api.corp.test/ (environment work)"),
            "{text}"
        );
        assert!(
            text.contains("  ok    dns  api.corp.test → 10.0.0.1 (3 ms)"),
            "{text}"
        );
        assert!(
            text.contains("  FAIL  tls  certificate signed by an unknown authority"),
            "{text}"
        );
        assert!(
            text.contains("→ Is your company's root CA installed?"),
            "{text}"
        );
        assert!(
            text.contains(
                "1. CN=api.corp.test  (issued by CN=Corp Root; valid 2026-01-01 to 2027-01-01)"
            ),
            "{text}"
        );
        assert!(
            text.contains("HTTPS_PROXY=http://me:••••@proxy:3128"),
            "{text}"
        );
        assert!(text.contains("Note: restart the daemon"), "{text}");
        assert!(text.contains("Something failed"), "{text}");
    }

    #[test]
    fn daemon_note_only_when_the_variables_differ() {
        let report = Diagnosis {
            proxy_env: proxy_env_vars(),
            ..Diagnosis::default()
        };
        assert_eq!(daemon_note(true, &report), None);
        assert_eq!(daemon_note(false, &report), None);
        let other = Diagnosis {
            proxy_env: vec![ProxyEnvVar {
                name: "ZZZ_NOT_A_REAL_PROXY_VAR".into(),
                value: "x".into(),
            }],
            ..Diagnosis::default()
        };
        assert!(daemon_note(true, &other).is_some_and(|n| n.contains("dispatch daemon stop")));
    }
}
