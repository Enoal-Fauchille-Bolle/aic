mod cli;
mod commands;
mod config;
mod git;
mod llm;
mod ui;

use anyhow::Result;
use cli::parse_args;
use config::Config;

#[tokio::main]
async fn main() -> Result<()> {
    // Load configuration
    let mut config = Config::load()?;

    // Parse CLI arguments
    let cli = parse_args();

    // Process commands or default behavior
    match &cli.command {
        Some(command) => {
            commands::handle_commands(command, &mut config).await?;
        }
        None => {
            // No subcommand provided, default to generate behavior using cli directly
            commands::generate_commit(&mut config, cli.auto_add, cli.auto_commit, cli.auto_push)
                .await?;
        }
    }

    Ok(())
}
