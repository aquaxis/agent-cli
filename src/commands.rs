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
    for line in provider_rows(cfg) {
        println!("{line}");
    }
    let sections = cfg.provider.configured.len();
    match sections {
        0 => {}
        1 => println!("  (the one above is a [provider.<name>] section of the configuration file)"),
        n => println!("  (the {n} above are [provider.<name>] sections of the configuration file)"),
    }
    Ok(())
}

/// The rows of `agent-cli providers`: one per backend, the built-in kinds
/// first (in the order of [`ai::SUPPORTED`]), then the providers a
/// `[provider.<name>]` section of the configuration file describes, in name
/// order. Pure, so the shape is pinned by tests.
fn provider_rows(cfg: &Config) -> Vec<String> {
    let mut rows: Vec<String> = ai::SUPPORTED
        .iter()
        .map(|kind| provider_row(kind.to_string(), cfg))
        .collect();

    // A provider of the user's own: the section is all it has. A section the
    // load could not read is listed as well — with the fault as its status —
    // so the file's own shape is what `providers` reports.
    for (name, section) in &cfg.provider.configured {
        let (model, key_status) = match section {
            config::ConfiguredSection::Read(entry) => {
                let model = entry.model.clone().unwrap_or_else(|| "-".into());
                let status = configured_key_status(name, entry, cfg);
                (model, status)
            }
            config::ConfiguredSection::Misread(error) => ("-".into(), error.clone()),
        };
        rows.push(format!("  - {name:<12} model={model:<20} {key_status}"));
    }
    rows
}

/// The key status of a configured provider, in the words of the task: with an
/// `api_key_env` the variable is asked as it is for the other kinds, without
/// one the need for a key follows the wire the section names.
///
/// The section alone decides. A variable it names is asked under the name of
/// the section — no kind of the program's, so a blank value counts as not set
/// whatever kind is selected: the key of a configured provider is the
/// authentication it sends, on either wire. On the anthropic one the missing
/// name refuses the build, on the openai one nothing is sent at all.
fn configured_key_status(name: &str, entry: &config::ProviderEntry, _cfg: &Config) -> String {
    match &entry.api_key_env {
        Some(env) => match config::api_key_from_env(name, env) {
            Some(_) => format!("env {env}: set"),
            None => format!("env {env}: NOT set"),
        },
        None => match entry.api.as_deref() {
            Some("anthropic") => "needs api_key_env (anthropic wire)".into(),
            _ => "no api_key_env configured (keyless)".into(),
        },
    }
}

/// The row of `kind`, in the shape every backend is listed in.
fn provider_row(kind: String, cfg: &Config) -> String {
    let entry = cfg.provider_entry(kind.as_str());
    let model = entry
        .and_then(|e| e.model.clone())
        .unwrap_or_else(|| "-".into());
    let key_status = match (kind.as_str(), entry) {
        ("claude" | "codex" | "strata" | "maya", Some(e)) => match &e.api_key_env {
            Some(env) => env_status(kind.as_str(), env),
            None => "no api_key_env configured (keyless)".into(),
        },
        // Needs a key and has a default for the name of the variable.
        ("coralbricks", _) => cfg
            .codex_wire_entry(kind.as_str())
            .and_then(|(_, e)| e.api_key_env)
            .map_or_else(|| "no config".into(), |env| env_status(kind.as_str(), &env)),
        ("ollama", Some(_)) | ("llama.cpp", Some(_)) => "local server".into(),
        // A key selects the cloud. `opencode-go` is always there and
        // has a default for the name of the variable.
        ("opencode", Some(_)) | ("opencode-go", Some(_)) => {
            let mut cfg = cfg.clone();
            cfg.provider.kind = kind.to_string();
            cfg.apply_opencode_go_defaults();
            match cfg.provider.opencode.and_then(|e| e.api_key_env) {
                Some(env) => env_status(kind.as_str(), &env),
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
    format!("  - {kind:<12} model={model:<20} {key_status}")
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
