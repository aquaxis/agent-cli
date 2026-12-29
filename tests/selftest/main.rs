//! The smoke test: the built program with the configured provider, a tool, IPC
//! and a child agent, in five stages.
//!
//! It uses the program from outside only. It asks the configured provider twice,
//! which may cost money, so `cargo test` alone does not start it:
//!
//! ```bash
//! cargo test --test selftest -- [--provider NAME] [--config FILE]... [--bin PATH]
//! ```

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use serde_json::json;
use toml::Table;

mod model;
mod peer;
mod program;

use model::Model;
use peer::Peer;
use program::{Program, Sandbox};

const HELP: &str = "\
Smoke test of agent-cli in 5 stages: provider, bash tool, IPC, child process,
answer of a child. Stages 1 and 5 ask the configured provider, which may cost money.

Usage: cargo test --test selftest -- [OPTIONS]

Options:
  --provider <NAME>  Backend to test, also a [provider.<name>] section of your own
                     [default: provider.kind of the configuration]
  --config <FILE>    Configuration of the program instead of the default files;
                     repeatable, later files override earlier ones
  --bin <PATH>       Program to test [default: the one cargo has just built]
  -h, --help         Print this help

Exit code: 0 if no stage failed, 1 if one did, 2 for a wrong option.
Relative paths count from the root of the source tree.";

#[derive(Default)]
struct Options {
    provider: Option<String>,
    configs: Vec<PathBuf>,
    bin: Option<PathBuf>,
    help: bool,
}

impl Options {
    fn parse(mut args: impl Iterator<Item = String>) -> Result<Self> {
        let mut options = Self::default();
        while let Some(arg) = args.next() {
            let (name, attached) = match arg.split_once('=') {
                Some((name, value)) => (name, Some(value.to_string())),
                None => (arg.as_str(), None),
            };
            match name {
                "-h" | "--help" if attached.is_none() => options.help = true,
                "--provider" | "--config" | "--bin" => {
                    let value = attached
                        .or_else(|| args.next())
                        .with_context(|| format!("{name} needs a value"))?;
                    match name {
                        "--provider" => options.provider = Some(value),
                        "--config" => options.configs.push(value.into()),
                        _ => options.bin = Some(value.into()),
                    }
                }
                _ => bail!("unknown option: {arg}"),
            }
        }
        Ok(options)
    }
}

fn main() -> ExitCode {
    let args = std::env::args_os().skip(1);
    let options = match Options::parse(args.map(|a| a.to_string_lossy().into_owned())) {
        Ok(options) => options,
        Err(e) => {
            eprintln!("error: {e}\n\n{HELP}");
            return ExitCode::from(2);
        }
    };
    if options.help {
        println!("{HELP}");
        return ExitCode::SUCCESS;
    }
    match run(options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(options: Options) -> Result<()> {
    let program = Program {
        bin: options
            .bin
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_agent-cli").into()),
    };
    let mut config = program.effective_config(&options.configs)?;
    if let Some(name) = options.provider {
        program::section(&mut config, "provider").insert("kind".into(), name.into());
    }

    println!("[selftest] stage 1 (provider OK round-trip)");
    let provider_ok = passed(provider_answers(&program, &config));

    println!("[selftest] stage 2 (tool execution: bash)");
    let mut all_ok = passed(bash_runs(&program, &config)) && provider_ok;

    println!("[selftest] stage 3 (IPC round-trip)");
    let child = Peer::start(
        &program,
        unreachable_config(),
        "selftest-child",
        Duration::from_secs(5),
    );
    let (child, answered) = match child {
        Ok(child) => {
            let answered = child_answers_ping(&child);
            (Some(child), answered)
        }
        Err(e) => (None, Err(e)),
    };
    all_ok &= passed(answered);

    println!("[selftest] stage 4 (subprocess registration + IPC)");
    all_ok &= passed(child_takes_a_prompt_and_ends(child));

    println!("[selftest] stage 5 (subprocess peer prompt + AI response)");
    if provider_ok {
        all_ok &= passed(child_answers(&program, config));
    } else {
        println!("[selftest]   SKIP (stage 1 failed, provider unreachable)");
    }

    println!(
        "[selftest] result  : {}",
        if all_ok { "OK" } else { "FAIL" }
    );
    ensure!(all_ok, "selftest reported failures");
    Ok(())
}

/// Whether the stage passed. A failure is printed, each further line of the
/// message below the first.
fn passed(stage: Result<()>) -> bool {
    let Err(e) = stage else { return true };
    let message = format!("{e:#}");
    let mut lines = message.lines();
    println!("[selftest]   FAIL: {}", lines.next().unwrap_or_default());
    for line in lines {
        println!("[selftest]     {line}");
    }
    false
}

/// Stage 1: the configured provider answers a `one-shot`.
fn provider_answers(program: &Program, config: &Table) -> Result<()> {
    let mut config = config.clone();
    // Nothing but the provider: no tools and no MCP servers.
    program::section(&mut config, "tools").insert("enabled".into(), toml::Value::Array(vec![]));
    config.remove("mcp");
    let sandbox = Sandbox::new(config)?;
    let mut command = program.one_shot(&sandbox, "Reply with the literal text OK.")?;
    let answer = program::run_one_shot(&mut command, &sandbox, program::Limit::OfTheAnswer)?;
    let (provider, model) = answer.agent;
    println!("[selftest]   provider: {provider} model={model}");
    println!("[selftest]   response: {}", answer.text.trim());
    ensure!(
        answer.text.to_uppercase().contains("OK"),
        "response did not contain OK token"
    );
    println!("[selftest]   stage 1 ok");
    Ok(())
}

/// Stage 2: the program runs `bash` when the model asks for it. The model is a
/// server of this process; `[tools]` is that of the configuration.
fn bash_runs(program: &Program, config: &Table) -> Result<()> {
    let model = Model::start()?;
    let mut config = config.clone();
    config.insert("provider".into(), model.provider().into());
    config.remove("mcp");
    // They are about what a real model may do.
    config.remove("permissions");
    let sandbox = Sandbox::new(config)?;
    let mut command = program.one_shot(&sandbox, "Run the command.")?;
    program::without_proxy(&mut command);
    let limit = program::Limit::Whole(Duration::from_secs(60));
    program::run_one_shot(&mut command, &sandbox, limit)?;
    ensure!(model.offered_bash(), "bash tool is not enabled");
    let output = model
        .tool_output()
        .context("the model was not told the result of the bash tool")?;
    ensure!(
        output.contains("selftest"),
        "bash tool did not echo selftest: {output}"
    );
    println!("[selftest]   stage 2 ok (bash tool executed)");
    Ok(())
}

/// The configuration of a child that never calls out.
fn unreachable_config() -> Table {
    let config = json!({
        "provider": {
            "kind": "ollama",
            "ollama": { "model": "selftest", "base_url": "http://127.0.0.1:65535" },
        },
        "tools": { "enabled": [] },
    });
    Table::try_from(config).expect("a table")
}

/// Stage 3: a child answers over its socket.
fn child_answers_ping(child: &Peer) -> Result<()> {
    child.ping()?;
    println!("[selftest]   stage 3 ok (Ping/Pong)");
    Ok(())
}

/// Stage 4: the registered child acknowledges a prompt, ends by itself when its
/// input does, and leaves neither socket nor registry entry.
fn child_takes_a_prompt_and_ends(child: Option<Peer>) -> Result<()> {
    let mut child = child.context("no child agent is running, see stage 3")?;
    child.ping()?;
    child.prompt("selftest-prompt")?;
    child.end_of_input();
    ensure!(
        child.ends_within(Duration::from_secs(3))?,
        "child agent did not exit on stdin EOF within 3s"
    );
    for (what, path) in [
        ("socket", &child.socket),
        ("registry meta", &child.meta_path),
    ] {
        ensure!(
            !path.exists(),
            "{what} file remained after exit: {}",
            path.display()
        );
    }
    println!(
        "[selftest]   stage 4 ok (subprocess {} registered, Ping/Pong + Prompt/Ack, EOF clean exit)",
        child.id
    );
    Ok(())
}

/// Stage 5: a child with the configured provider answers a prompt it is sent.
fn child_answers(program: &Program, mut config: Table) -> Result<()> {
    program::section(&mut config, "tools").insert("enabled".into(), toml::Value::Array(vec![]));
    let mut child = Peer::start(program, config, "selftest-peer", Duration::from_secs(10))?;
    child.prompt("Reply with a single word: HELLO")?;
    let text = child.answer(Duration::from_secs(90))?;
    child.end_of_input();
    child.ends_within(Duration::from_secs(5))?;
    let preview: String = text.chars().take(80).collect();
    println!(
        "[selftest]   stage 5 ok (peer responded: \"{preview}{}\")",
        if text.chars().count() > 80 { "..." } else { "" }
    );
    Ok(())
}
