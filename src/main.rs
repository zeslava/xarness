mod adapters;
mod agent;
mod config;
mod domain;
mod metrics;
mod process;
mod repomap;
mod session;
mod skills;
mod subagents;
mod tools;
mod tui;

use std::sync::Arc;

use anyhow::Result;
use clap::Parser;

#[derive(Parser)]
#[command(name = "xarness", about = "Terminal coding agent", version)]
struct Cli {
    /// Resume the last session.
    #[arg(short = 'c', long = "continue")]
    resume: bool,
    #[command(subcommand)]
    command: Option<Subcommand>,
}

#[derive(clap::Subcommand)]
enum Subcommand {
    /// Manage MCP servers.
    Mcp(Mcp),
}

#[derive(clap::Args)]
struct Mcp {
    #[command(subcommand)]
    command: adapters::mcp::McpCommand,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Cli::parse();
    let config = config::Config::load()?;
    let root = std::env::current_dir()?.canonicalize()?;
    if let Some(Subcommand::Mcp(mcp)) = args.command {
        return adapters::mcp::command(&config, mcp.command, &root).await;
    }
    let skills = Arc::new(skills::Skills::discover(&root, &config.skills));
    let lsp = Arc::new(adapters::lsp::Manager::new(config.lsp.clone())?);
    tui::run(
        config,
        tools::ToolRegistry::new(root, Arc::clone(&skills)).with_lsp(lsp),
        skills,
        args.resume,
    )
    .await
}
