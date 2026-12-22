use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    version,
    about = "Document editor for people and AI agents",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    /// Documents to open in the app
    files: Vec<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Serve MCP over stdio, through the running app if there is one
    Mcp,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Some(Command::Mcp) => mcp_server::serve_stdio(),
        None => {
            // AI clients see these paths and run in other directories.
            let files = cli
                .files
                .iter()
                .map(std::path::absolute)
                .collect::<Result<_, _>>()?;
            workspace::run(files);
            Ok(())
        }
    }
}
