use clap::Parser;
use tracing_subscriber::EnvFilter;

mod agent;
mod ai;
mod app;
mod cli;
mod clip;
mod commands;
mod config;
mod custom_commands;
mod editor;
mod error;
mod history;
mod id;
mod ipc;
mod log;
mod mcp;
mod permissions;
mod persona;
mod scroll;
mod select;
mod shell;
mod swarm;
mod theme;
mod tools;
mod update;

use crate::cli::{Cli, Command, ConfigAction, McpAction};
use crate::error::Result;

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    init_tracing(matches!(
        cli.command,
        Some(Command::OneShot { quiet: true, .. })
    ));
    // App termination: when run() returns Ok, all Drops have already executed, so we
    // exit immediately without waiting for the tokio runtime to shut down. (If the
    // `tokio::io::stdin()` internal blocking thread remains, runtime drop waits until
    // EOF, delaying termination via SIGINT/SIGTERM.) Only a tool command that is being
    // ended is waited for.
    match run(cli).await {
        Ok(()) => shell::exit(0),
        Err(e) => {
            eprintln!("error: {e}");
            shell::exit(1);
        }
    }
}

/// Notices go to stderr. `quiet` leaves the errors only, whatever `RUST_LOG` says.
fn init_tracing(quiet: bool) {
    let filter = if quiet {
        EnvFilter::new("error")
    } else {
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn,agent_cli=info"))
    };
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
}

async fn run(cli: Cli) -> Result<()> {
    // Ahead of everything that can fail or start a process: the reason has to
    // reach the main agent, and stdin must not reach a child.
    if matches!(cli.command, Some(Command::Serve { sub_agent: true })) {
        return app::run_sub_agent(&cli.config, cli.run_args).await;
    }

    let source = config::resolve_path(&cli.config)?;

    match cli.command.unwrap_or(Command::Run) {
        Command::Run => {
            let cfg = config::load(&source)?;
            app::run(cfg, source, cli.run_args).await
        }
        Command::Serve { .. } => {
            let cfg = config::load(&source)?;
            app::run_headless(cfg, source, cli.run_args).await
        }
        Command::OneShot { prompt, .. } => {
            let cfg = config::load(&source)?;
            app::run_oneshot(cfg, source, cli.run_args, prompt).await
        }
        Command::Spawn => {
            let cfg = config::load(&source)?;
            commands::spawn(&cfg, &source, cli.run_args).await
        }
        Command::Stop { peer } => {
            let cfg = config::load(&source)?;
            commands::stop(&cfg, &peer).await
        }
        Command::List { group } => {
            let cfg = config::load(&source)?;
            commands::list(&cfg, group.as_deref()).await
        }
        Command::Groups => {
            let cfg = config::load(&source)?;
            commands::groups(&cfg).await
        }
        Command::Send { peer, text } => {
            let cfg = config::load(&source)?;
            commands::send(&cfg, &peer, &text).await
        }
        Command::Ask {
            peer,
            text,
            timeout,
        } => {
            let cfg = config::load(&source)?;
            commands::ask(&cfg, &peer, &text, timeout).await
        }
        Command::Providers => {
            let cfg = config::load(&source)?;
            commands::providers(&cfg).await
        }
        Command::Doctor => {
            let mut cfg = config::load(&source)?;
            commands::doctor(&mut cfg, &source).await
        }
        // `update` depends only on compile-time identity + the network, not on
        // the config file, so it is dispatched without `config::load`.
        Command::Update {
            check,
            force,
            yes,
            git_ref,
        } => {
            update::run(update::UpdateOpts {
                check,
                force,
                yes,
                git_ref,
            })
            .await
        }
        Command::Selftest { provider } => {
            let cfg = config::load(&source)?;
            commands::selftest(&cfg, &source, provider.as_deref()).await
        }
        Command::Config { action } => match action {
            ConfigAction::Show => {
                let cfg = config::load(&source)?;
                commands::config_show(&cfg)
            }
            ConfigAction::Edit => commands::config_edit(&source),
            ConfigAction::Path => {
                // Every layer, lowest priority first — printing only the top
                // one would hide the file most keys actually come from.
                for path in &source.layers {
                    println!("{}", path.display());
                }
                Ok(())
            }
        },
        Command::Mcp { action } => match action {
            McpAction::List => {
                let cfg = config::load(&source)?;
                commands::mcp_list(&cfg).await
            }
        },
    }
}
