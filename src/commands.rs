//! The subcommands that are not a session of their own.

use std::path::PathBuf;

use crate::ai;
use crate::config::{self, Config, ConfigSource};
use crate::error::{AppError, Result};

mod doctor;
mod launch;
mod peers;
mod selftest;

pub use doctor::doctor;
pub use launch::{spawn, spawn_detached, start_sub_agent, SubAgent};
pub use peers::{ask, groups, list, request_stop, send, stop, stop_peer, Stop};
pub use selftest::selftest;

pub async fn providers(cfg: &Config) -> Result<()> {
    println!("Active provider: {}", cfg.provider.kind);
    println!();
    println!("Supported backends:");
    for kind in ai::SUPPORTED {
        let entry = cfg.provider_entry(kind);
        let model = entry
            .and_then(|e| e.model.clone())
            .unwrap_or_else(|| "-".into());
        let key_status = match (*kind, entry) {
            ("claude" | "codex" | "strata" | "maya", Some(e)) => match &e.api_key_env {
                Some(env) => env_status(kind, env),
                None => "no api_key_env configured (keyless)".into(),
            },
            // Needs a key and has a default for the name of the variable.
            ("coralbricks", _) => cfg
                .codex_wire_entry(kind)
                .and_then(|(_, e)| e.api_key_env)
                .map_or_else(|| "no config".into(), |env| env_status(kind, &env)),
            ("ollama", Some(_)) | ("llama.cpp", Some(_)) => "local server".into(),
            // A key selects the cloud. `opencode-go` is always there and
            // has a default for the name of the variable.
            ("opencode", Some(_)) | ("opencode-go", Some(_)) => {
                let mut cfg = cfg.clone();
                cfg.provider.kind = kind.to_string();
                cfg.apply_opencode_go_defaults();
                match cfg.provider.opencode.and_then(|e| e.api_key_env) {
                    Some(env) => env_status(kind, &env),
                    None => "local server".into(),
                }
            }
            // No API key of its own: it runs the Claude Code CLI, which brings
            // its own authentication. What matters is whether the binary exists.
            ("claude-cli", entry) => {
                let raw = entry
                    .and_then(|e| e.bin.clone())
                    .unwrap_or_else(|| "claude".into());
                match ai::claude_code::resolve_bin(&raw) {
                    Ok(path) => format!("bin {}", path.display()),
                    Err(_) => format!("bin {raw}: NOT found"),
                }
            }
            // Same shape as claude-cli: no api_key_env — the provider runs
            // the codex CLI, which carries its own authentication. What
            // matters is whether the binary exists.
            ("codex-cli", entry) => {
                let raw = entry
                    .and_then(|e| e.bin.clone())
                    .unwrap_or_else(|| "codex".into());
                match ai::codex_code::resolve_bin(&raw) {
                    Ok(path) => format!("bin {}", path.display()),
                    Err(_) => format!("bin {raw}: NOT found"),
                }
            }
            (_, _) => "no config".into(),
        };
        println!("  - {kind:<12} model={model:<20} {key_status}");
    }
    Ok(())
}

fn env_status(kind: &str, env: &str) -> String {
    match config::api_key_from_env(kind, env) {
        Some(_) => format!("env {env}: set"),
        None => format!("env {env}: NOT set"),
    }
}

/// `agent-cli mcp list` — connect to the configured MCP servers and print each
/// server's status and the tools it exposes (namespaced `mcp__<server>__<tool>`).
/// A server that fails to connect is reported but does not abort the command.
pub async fn mcp_list(cfg: &Config) -> Result<()> {
    if cfg.mcp.servers.is_empty() {
        println!("No MCP servers configured. Add a [[mcp.servers]] entry to your config.");
        return Ok(());
    }
    for probe in crate::mcp::probe_all(&cfg.mcp).await {
        if !probe.enabled {
            println!("- {} (disabled)", probe.name);
            continue;
        }
        match probe.outcome {
            Ok(tools) => {
                println!("- {} ({} tool(s))", probe.name, tools.len());
                for t in tools {
                    println!("    {t}");
                }
            }
            Err(e) => println!("- {} ERROR: {e}", probe.name),
        }
    }
    Ok(())
}

/// Print multi-line details of `AppError::Provider` to stdout with indentation. Since
/// `ProviderError::Display` returns a string containing newlines, each line gets a prefix.
fn print_provider_error(indent: &str, e: &AppError) {
    let s = e.to_string();
    let mut iter = s.lines();
    if let Some(first) = iter.next() {
        println!("{indent}FAIL: {first}");
    }
    for line in iter {
        println!("{indent}  {line}");
    }
}

pub fn config_show(cfg: &Config) -> Result<()> {
    let s = toml::to_string_pretty(cfg)?;
    println!("{s}");
    Ok(())
}

/// Write the user-level configuration file if there is none. `explicit` are the
/// files of `--config`; they only matter for what `config edit` would open.
pub fn setup(explicit: &[PathBuf]) -> Result<()> {
    let path = config::default_path()?;
    let shown = path.display();
    let created = config::write_default(&path)
        .map_err(|e| AppError::config(format!("cannot create {shown}: {e}")))?;
    if !created {
        // Only a link can be there and lead nowhere.
        let there = std::fs::metadata(&path).map_err(|e| {
            let to = std::fs::read_link(&path).unwrap_or_default();
            AppError::config(format!(
                "{shown} is a link to {}, which cannot be read: {e}",
                to.display()
            ))
        })?;
        if there.is_dir() {
            return Err(AppError::config(format!("{shown} is a directory")));
        }
        println!("{shown} exists already; it was not changed.");
        return Ok(());
    }
    let written = config::load(&ConfigSource {
        layers: vec![path.clone()],
        from_explicit: true,
        absent_base: false,
    })?;
    println!("created {shown}");
    println!("provider: {}", written.provider.kind);
    if explicit.is_empty() && config::local_path().is_none() {
        println!("to change it, run `agent-cli config edit`");
    } else {
        println!("to change it, edit that file (`agent-cli config edit` opens another one here)");
    }
    Ok(())
}

/// Open the highest-priority layer — the project file when there is one, since
/// that is the file an edit in this directory is meant to change.
pub fn config_edit(source: &ConfigSource) -> Result<()> {
    let editor = std::env::var("EDITOR").unwrap_or_else(|_| "vi".to_string());
    let status = std::process::Command::new(editor)
        .arg(source.path())
        .status()?;
    if !status.success() {
        return Err(AppError::Other("editor exited with non-zero status".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
