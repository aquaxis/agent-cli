# Contributing Guide

Contributions to `agent-cli` are welcome. This document summarizes the basic rules for development participation.

## Prerequisites

- Linux (x86_64 / aarch64)
- Rust stable (pinned in `rust-toolchain.toml`)
- `cargo` / `git` / `bash`

## Development Flow

```bash
# 1. Clone
git clone https://github.com/aquaxis/agent-cli.git
cd agent-cli

# 2. Build / test
cargo build
cargo test

# 3. Lint and format
cargo fmt --all
cargo clippy --all-targets -- -D warnings
cargo clippy --test selftest -- -D warnings

# 4. Local verification
cargo run --quiet -- providers
cargo run --quiet -- doctor
```

Before creating a PR, ensure the following passes:

- `cargo build` (zero warnings)
- `cargo clippy --all-targets -- -D warnings`, and `cargo clippy --test selftest -- -D warnings` for the smoke test, which `--all-targets` leaves out
- `cargo test`
- `cargo fmt --check`
- `cargo doc --no-deps` (public APIs must have rustdoc comments)

If you have a live environment (API keys or a local LLM server), also run the smoke test, `cargo test --test selftest -- --provider <name>` (`-- --help` lists its options). It asks the provider twice, which may cost money, so `cargo test` alone does not start it. `./scripts/manual_acceptance.sh` runs it for several backends. The script aggregates SKIP / PASS / FAIL and detects failures via exit code.

```bash
ANTHROPIC_API_KEY=sk-ant-... \
  OPENAI_API_KEY=sk-...     \
  OLLAMA_URL=http://127.0.0.1:11434 \
  ./scripts/manual_acceptance.sh
```

## Documentation Rules

PRs that add, change, or deprecate features must update the relevant documents **within the same PR**:

- `README.md` (quick start, main commands, configuration, backend table)
- `README_ja.md` (the maintained translation — it is kept **structurally identical** to `README.md`: same headings in the same order, same highlight bullets, same defaults and examples)
- `doc/usage.md` (commands, REPL specification, key bindings)
- `doc/config.md` (config key additions / changes — the key table, the layout map in §2 and the sample configurations in §4)
- `doc/architecture.md` (new modules belong in the §2 module tree, new subsystems in §3.1)
- `doc/providers/<kind>.md` (backend-specific behavior)
- `doc/tools.md` (tool specifications)
- `doc/personas.md` (persona format / resolution changes)
- `doc/troubleshooting.md` (known failures and fixes)
- `example/config.example.toml` **and** the `DEFAULT_CONFIG` template in `src/config/load.rs` (both claim to cover every section; a new config key belongs in both)
- The REPL's own `/help` text in `src/app/slash/help.rs` (it is the only documentation a user sees inside the session — new commands *and* new prompt behaviours belong there)
- `CHANGELOG.md` (`[Unreleased]` section with Added / Changed / Fixed / Removed; list the documents you touched in the entry's "Docs updated:" line)
- `rustdoc` (public APIs require `///`)

When a change alters behaviour that an existing document already describes, **remove or correct the old statement** rather than only adding the new one — most documentation defects in this project have been a stale sentence left next to a correct one.

## Specification Files

`/.aiprj/AI_PRJ_REQUIREMENTS.md` / `AI_PRJ_DESIGN.md` / `AI_PRJ_TASKS.md` are specification documents that drive AI-assisted development. If the implementation diverges from the spec, **update the spec first** or reconcile both within the same PR.

## Where Tests Go

Unit tests stand in `tests/unit/`, which mirrors `src/`; `src/` holds no test code. The tests of `src/<path>.rs` go to `tests/unit/<path>.rs` (those of `src/<dir>/mod.rs` to `tests/unit/<dir>.rs`), and the file under test ends with the line that names them, its path relative to the file's own directory:

```rust
#[cfg(test)]
#[path = "../../tests/unit/tools/read.rs"]
mod tests;
```

Tests that start the built program are integration tests and go directly to `tests/`. What needs a real provider belongs to the smoke test in `tests/selftest/`. See `doc/architecture.md` §2.

## Adding a New Backend

1. Create `src/ai/<kind>.rs` and implement `trait Provider`
2. Add a branch in `src/ai/mod.rs::build`
3. Add the name to `src/ai/mod.rs::SUPPORTED`
4. Update dependencies in `Cargo.toml` as needed
5. Add the `[provider.<kind>]` section to `ProviderRoot` in `src/config/sections.rs`, and the kind to `KNOWN_KINDS` and `Config::provider_entry` in `src/config.rs`; the defaults of its keys belong to the backend's constructor
6. Create `doc/providers/<kind>.md` documenting auth, recommended models, and supported features
7. Verify display in `src/commands.rs::providers`
8. Tests: unit tests for the parser in `tests/unit/ai/<kind>.rs`, named by the module line in `src/ai/<kind>.rs`; the HTTP flow against the stub server in `tests/unit/ai/wire_tests.rs`
9. Ensure `agent-cli doctor` runs without errors

## Adding a New Tool

1. Create `src/tools/<name>.rs` and implement `trait Tool`
2. Add to the table in `src/tools/mod.rs::ToolRegistry::build`
3. Consider adding to `tools.enabled` in the default config `src/config/load.rs::DEFAULT_CONFIG`
4. Document argument schema, return values, and limitations in `doc/tools.md`
5. Tests: `tokio::test` for success and error cases in `tests/unit/tools/<name>.rs`, named by the module line in `src/tools/<name>.rs`
6. Verify that the tool can be controlled via persona `allowed_tools` / `denied_tools`
7. Give the tool a **gated argument** in `permissions::subject_of`, or record
   that it has none. A tool missing from that table can only ever be named by a
   bare `tool` rule, so `[permissions]` cannot express "this tool, but only for
   X" about it. The choice is deliberate either way — a tool whose subject is a
   guess is a tool whose rules cannot be trusted — so document it in
   `doc/config.md` §12's table along with the rest.

## Commit Messages

Use concise imperative form (English or Japanese), keeping PR-level scope in mind. Examples:

- `feat(ollama): add tool_calls parsing`
- `fix(ipc): cleanup stale sockets on PID disappearance`
- `docs(config): explain registry_dir sharing`

## License

Code contributed to this project is published under the MIT License.