//! `agent-cli doctor`: check the configuration and what it points to.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::print_provider_error;
use crate::ai;
use crate::config::{api_key_from_env, Config, ConfigSource, ResolvedKind};
use crate::error::{AppError, Result};

pub async fn doctor(cfg: &mut Config, source: &ConfigSource) -> Result<()> {
    report_config_chain(source);
    report_permissions(cfg);
    for line in clipboard_report(&cfg.ui.copy_command, crate::clip::in_tmux()) {
        println!("{line}");
    }
    for line in logo_theme_report(&cfg.ui.logo_theme) {
        println!("{line}");
    }
    for line in logo_animation_report(&cfg.ui.logo_animation) {
        println!("{line}");
    }
    let mut all_ok = check_mcp_servers(cfg).await;
    // Before normalization so opencode-go appears as-is.
    all_ok &= check_provider_kind(cfg);

    // Normalize opencode-go → opencode with Go defaults before further checks
    cfg.apply_opencode_go_defaults();
    // The same for the kinds on the codex wire, which keep their name
    cfg.apply_codex_wire_defaults();

    all_ok &= check_cli_backend(cfg).await;
    all_ok &= check_api_key(cfg);
    all_ok &= check_dir("registry dir    ", &cfg.registry_dir()?);
    all_ok &= check_dir("log dir         ", &cfg.log_dir()?);
    all_ok &= check_bash().await;
    all_ok &= check_connection(cfg, source).await;
    finish(all_ok)
}

/// The whole chain, lowest priority first. A value that surprises someone is
/// usually a value from a layer they forgot they had.
fn report_config_chain(source: &ConfigSource) {
    for (i, path) in source.layers.iter().enumerate() {
        let rank = if i + 1 == source.layers.len() {
            "config path     "
        } else {
            "config base     "
        };
        let state = if path.exists() { "" } else { "  (absent)" };
        println!("[doctor] {rank}: {}{state}", path.display());
    }
    println!("[doctor] config explicit : {}", source.from_explicit);
}

// Each `check_…` prints its lines and returns whether all is well.

/// MCP servers check (fail-soft: a bad server is reported here but never
/// aborts startup — see `mcp::connect_all`).
async fn check_mcp_servers(cfg: &Config) -> bool {
    let mut ok = true;
    if !cfg.mcp.servers.is_empty() {
        println!("[doctor] mcp servers     :");
        for probe in crate::mcp::probe_all(&cfg.mcp).await {
            if !probe.enabled {
                println!("[doctor]   {} ... DISABLED", probe.name);
                continue;
            }
            match probe.outcome {
                Ok(tools) => {
                    println!("[doctor]   {} ... OK ({} tool(s))", probe.name, tools.len())
                }
                Err(e) => {
                    println!("[doctor]   {} ... FAIL ({e})", probe.name);
                    ok = false;
                }
            }
        }
    }
    ok
}

/// The verdict of [`check_provider_kind`], before it is printed: whether the
/// selected kind answers, and what the check says when it does not. Pure, so
/// the decision is pinned by tests without a run of `doctor`.
pub(super) fn provider_kind_verdict(cfg: &Config, kind: &str) -> Verdict {
    if cfg.resolve_kind(kind).is_some() {
        // A kind the program knows and a provider of the user's own from a
        // section of the file both answer here.
        return Verdict::Ok;
    }
    // Nothing answers for the name: `try_resolve_kind` still knows its
    // reasons — a section that could not be read (told by its error) and
    // today's unknown kind.
    let error = cfg.try_resolve_kind(kind).unwrap_err().to_string();
    Verdict::Unknown(error)
}

/// Outcome of a check that prints `... OK` or its refusal.
pub(super) enum Verdict {
    Ok,
    Unknown(String),
}

fn check_provider_kind(cfg: &Config) -> bool {
    let kind = cfg.provider.kind.as_str();
    print!("[doctor] provider kind   : {kind} ... ");
    match provider_kind_verdict(cfg, kind) {
        Verdict::Ok => {
            println!("OK");
            true
        }
        Verdict::Unknown(message) => {
            println!("UNKNOWN provider");
            println!("[doctor]   {message}");
            false
        }
    }
}

/// Claude Code and Codex Code have no api_key_env: these backends drive the
/// `claude` and the `codex` CLI, which carry their own authentication. Check
/// the binary.
async fn check_cli_backend(cfg: &Config) -> bool {
    let kind = cfg.provider.kind.as_str();
    let (label, default, resolve): (_, _, fn(&str) -> Result<PathBuf>) = match kind {
        "claude-cli" => ("claude binary   ", "claude", ai::claude_code::resolve_bin),
        "codex-cli" => ("codex binary    ", "codex", ai::codex_code::resolve_bin),
        _ => return true,
    };
    let raw = cfg
        .provider_entry(kind)
        .and_then(|e| e.bin.clone())
        .unwrap_or_else(|| default.into());
    print!("[doctor] {label}: {raw} ... ");
    let path = match resolve(&raw) {
        Ok(path) => path,
        Err(e) => {
            println!("NOT found");
            println!("[doctor]   {e}");
            return false;
        }
    };
    let version = tokio::time::timeout(
        Duration::from_secs(20),
        tokio::process::Command::new(&path)
            .arg("--version")
            .output(),
    )
    .await;
    match version {
        Ok(Ok(out)) if out.status.success() => {
            println!(
                "OK ({}, {})",
                path.display(),
                String::from_utf8_lossy(&out.stdout).trim()
            );
            return true;
        }
        Ok(Ok(out)) => println!("FAIL ({} at {})", out.status, path.display()),
        Ok(Err(e)) => println!("FAIL ({e})"),
        Err(_) => println!("FAIL (--version timed out)"),
    }
    false
}

/// API key check (if applicable)
fn check_api_key(cfg: &Config) -> bool {
    let kind = cfg.provider.kind.as_str();
    let Some(env) = cfg
        .provider_entry(kind)
        .and_then(|entry| entry.api_key_env.as_ref())
    else {
        return true;
    };
    print!("[doctor] api key env     : {env} ... ");
    if api_key_from_env(kind, env).is_some() {
        println!("set");
        return true;
    }
    println!("NOT set");
    api_key_verdict(cfg, kind)
}

/// The verdict of [`check_api_key`], before it is printed: whether the variable
/// the section names, which the environment does not hold, is a failure of this
/// check. The resolved section decides, not a list of names; pure, so the
/// decision is pinned by tests without a run of `doctor`.
pub(super) fn api_key_verdict(cfg: &Config, kind: &str) -> bool {
    let Some(env) = cfg
        .provider_entry(kind)
        .and_then(|entry| entry.api_key_env.as_deref())
    else {
        // Nothing written: nothing is asked of the environment. On the openai
        // wire no key is sent, and on the anthropic one a section that names
        // no variable builds no provider — the kind check has told its
        // refusal of that — so this check has nothing to fail for.
        return true;
    };
    if api_key_from_env(kind, env).is_some() {
        return true;
    }
    match cfg.resolve_kind(kind) {
        // codex and claude ask their key of the environment, as they always
        // have: a variable their section names has to hold one.
        Some(ResolvedKind::Known("codex" | "claude")) => false,
        // A provider built from a section — one of the table's kinds with a
        // variable of its own, coralbricks' among them, and the others with
        // one the section wrote, llama.cpp included, or a provider of the
        // user's own on either wire — sends what that variable holds: on the
        // openai wire the key the section names, on the anthropic one the key
        // it asks of the section. A written one the environment cannot answer
        // is the failure the build reports at the request.
        Some(ResolvedKind::Configured(_)) => false,
        // The CLI kinds carry their own authentication and the local servers
        // are asked for no key, as it always has been: a variable one of them
        // writes, when the environment lacks it, is no failure of this check —
        // the request tells what became of it.
        _ => true,
    }
}

fn check_dir(label: &str, dir: &Path) -> bool {
    print!("[doctor] {label}: {} ... ", dir.display());
    match std::fs::create_dir_all(dir) {
        Ok(_) => {
            println!("OK");
            true
        }
        Err(e) => {
            println!("ERROR ({e})");
            false
        }
    }
}

async fn check_bash() -> bool {
    print!("[doctor] bash            : ");
    match tokio::process::Command::new("bash")
        .arg("-c")
        .arg("echo agent-cli")
        .output()
        .await
    {
        Ok(o) if o.status.success() => {
            println!("OK");
            return true;
        }
        Ok(o) => println!(
            "FAIL (exit={:?}, stderr={})",
            o.status.code(),
            String::from_utf8_lossy(&o.stderr)
        ),
        Err(e) => println!("FAIL ({e})"),
    }
    false
}

/// Provider connectivity (best-effort).
/// Cloud routing models (e.g. ollama's `*:cloud` tag) can take tens of seconds on cold start,
/// so the response gets 60 seconds to begin.
async fn check_connection(cfg: &mut Config, source: &ConfigSource) -> bool {
    println!("[doctor] provider conn   :");
    let provider = match ai::build(cfg, source) {
        Ok(p) => p,
        Err(e) => {
            print_provider_error("[doctor]   ", &e);
            return false;
        }
    };
    let messages = vec![ai::Message::User {
        content: "ping".into(),
    }];
    let conn = tokio::time::timeout(
        Duration::from_secs(60),
        provider.complete_stream(&messages, &[]),
    )
    .await;
    match conn {
        Ok(Ok(_)) => {
            println!("[doctor]   OK (stream initiated)");
            return true;
        }
        Ok(Err(e)) => print_provider_error("[doctor]   ", &e),
        Err(_) => println!("[doctor]   TIMEOUT (>60s)"),
    }
    false
}

fn finish(ok: bool) -> Result<()> {
    if ok {
        println!("[doctor] result          : OK");
        Ok(())
    } else {
        println!("[doctor] result          : FAIL");
        Err(AppError::Other("doctor reported failures".into()))
    }
}

/// Print the permission rules and every warning they produced.
///
/// A rule that does not do what its author expected is the failure mode this
/// feature has to make diagnosable, so the warnings are reported here as well
/// as at startup.
fn report_permissions(cfg: &Config) {
    let ruleset = crate::permissions::Ruleset::from_config(&cfg.permissions);
    println!(
        "[doctor] permissions     : {} deny, {} allow, default_mode = {}",
        ruleset.deny_len(),
        ruleset.allow_len(),
        ruleset.default_mode(),
    );
    for warning in ruleset.warnings() {
        println!("[doctor]   warning: {warning}");
    }
}

/// The `doctor` clipboard lines: the route a copied selection takes and, for
/// the OSC 52 route, what has to hold before the sequence actually arrives.
/// Pure, so the wording is pinned by tests rather than by a terminal. It
/// never reports a failure — a route with unmet prerequisites is not a broken
/// configuration, and the `[clip]` line already names its route per copy.
/// The line `doctor` prints on `[ui] logo_theme`: the theme in use, or the
/// default with the reason when the written name is not one of the three.
/// Pure, so it is a unit test.
pub(super) fn logo_theme_report(logo_theme: &str) -> Vec<String> {
    let known = crate::app::logo_themes();
    if known.contains(&logo_theme) {
        vec![format!("[doctor] logo theme       : {logo_theme}")]
    } else {
        vec![format!(
            "[doctor] logo theme       : ocean ([ui] logo_theme \"{logo_theme}\" is not one of {}, {} or {}; the default is shown)",
            known[0], known[1], known[2]
        )]
    }
}

/// The line `doctor` prints on `[ui] logo_animation`: the value in use, or
/// the default with the reason when the written name is not one of the two.
/// Pure, so it is a unit test.
pub(super) fn logo_animation_report(logo_animation: &str) -> Vec<String> {
    let known = crate::app::logo_animations();
    if known.contains(&logo_animation) {
        vec![format!("[doctor] logo animation   : {logo_animation}")]
    } else {
        vec![format!(
            "[doctor] logo animation   : decode ([ui] logo_animation \"{logo_animation}\" is not one of {}; the default is shown)",
            known.join(" or ")
        )]
    }
}

pub(super) fn clipboard_report(copy_command: &str, in_tmux: bool) -> Vec<String> {
    let cmd = copy_command.trim();
    if !cmd.is_empty() {
        return vec![format!(
            "[doctor] clipboard route  : {cmd} ([ui] copy_command) — the [clip] line reports its exit status"
        )];
    }
    let mut lines = vec![String::from(
        "[doctor] clipboard route  : osc52 (set [ui] copy_command to override)",
    )];
    if in_tmux {
        lines.push(
            "[doctor] clipboard tmux   : both forms are sent — `set -g allow-passthrough on` delivers the wrapped form, `set -g set-clipboard on` delivers the bare form (tmux re-emits it when it sees an `Ms` capability for the outer terminal); until one is set, a paste comes up empty"
                .to_string(),
        );
    } else {
        lines.push(
            "[doctor] clipboard note   : the [clip] line confirms the send, not the arrival — a terminal that ignores OSC 52 looks exactly like a success; set [ui] copy_command if a paste comes up empty"
                .to_string(),
        );
    }
    lines
}
