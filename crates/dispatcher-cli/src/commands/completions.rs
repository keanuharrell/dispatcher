//! `dispatch completions <SHELL>`: shell completion scripts (clap_complete).

use std::io::Write;

use clap::Args;
use clap_complete::Shell;

use crate::exit::Code;

#[derive(Debug, Args)]
#[command(after_help = "Examples:\n  \
    dispatch completions zsh > \"${fpath[1]}/_dispatch\"\n  \
    dispatch completions bash > ~/.local/share/bash-completion/completions/dispatch\n  \
    dispatch completions fish > ~/.config/fish/completions/dispatch.fish")]
pub struct CompletionsArgs {
    /// bash, zsh, fish, elvish or powershell.
    #[arg(value_enum, value_name = "SHELL")]
    pub shell: Shell,
}

pub fn run(args: &CompletionsArgs) -> anyhow::Result<Code> {
    let mut cmd = crate::cli::command();
    let mut script = Vec::new();
    clap_complete::generate(args.shell, &mut cmd, "dispatch", &mut script);
    // A closed pipe (`| head`) is not an error worth a panic.
    match std::io::stdout().write_all(&script) {
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => Err(e.into()),
        _ => Ok(Code::OK),
    }
}
