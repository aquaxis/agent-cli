//! The configuration: what the files say, and what the start adds to it.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::error::{AppError, Result};

mod layers;
mod load;
mod sections;

pub use layers::*;
pub use load::{load, write_default};
pub use sections::*;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub provider: ProviderRoot,
    #[serde(default)]
    pub runtime: RuntimeConfig,
    #[serde(default)]
    pub tools: ToolsConfig,
    #[serde(default)]
    pub ui: UiConfig,
    #[serde(default)]
    pub history: HistoryConfig,
    #[serde(default)]
    pub mcp: McpConfig,
    #[serde(default)]
    pub shell: ShellConfig,
    #[serde(default)]
    pub spawn: SpawnConfig,
    #[serde(default)]
    pub permissions: PermissionsConfig,
    /// Not from the file, and never written to one.
    #[serde(skip)]
    pub start: Start,
}

/// What the provider has to know of the way this process was started. Whoever
/// builds a provider for an agent fills it in; the default offers the least.
#[derive(Debug, Clone, Default)]
pub struct Start {
    /// A person sits at the prompt and is asked about the tool calls: the start
    /// on a terminal and the sub-agents it runs its turns in. False with piped
    /// input, where the next line would be taken for the answer, and in
    /// `one-shot`, `serve` and every agent launched by `spawn`, which ask nobody.
    pub at_prompt: bool,
    /// The persona's lists.
    pub allowed_tools: Option<Vec<String>>,
    pub denied_tools: Option<Vec<String>>,
}

impl Start {
    pub fn new(at_prompt: bool, persona: &crate::persona::Persona) -> Self {
        Self {
            at_prompt,
            allowed_tools: persona.frontmatter.allowed_tools.clone(),
            denied_tools: persona.frontmatter.denied_tools.clone(),
        }
    }

    /// The settings of a CLI child backend in this start. Without a person at
    /// the prompt an `agent_tools` that is not written means `[]`.
    pub fn cli_entry(&self, entry: Option<&ProviderEntry>) -> ProviderEntry {
        let mut entry = entry.cloned().unwrap_or_default();
        if !self.at_prompt {
            entry.agent_tools.get_or_insert_with(Vec::new);
        }
        entry
    }
}

pub fn expand_path(p: &str) -> Result<PathBuf> {
    let expanded = shellexpand::full(p)
        .map_err(|e| AppError::config(format!("path expansion failed: {e}")))?;
    Ok(PathBuf::from(expanded.into_owned()))
}

/// Format an API key value for masked display.
///
/// Keys of 8 or more characters are shown as "first 4 chars + `...` + last 4 chars".
/// Shorter keys return `***` to avoid leaking the value length.
/// Empty strings return an empty string (callers should check `Option` first to
/// distinguish "not set").
pub fn mask_api_key(key: &str) -> String {
    if key.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = key.chars().collect();
    if chars.len() < 8 {
        return "***".to_string();
    }
    let head: String = chars.iter().take(4).collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}...{tail}")
}

/// What the generated config puts into `[provider.opencode]`.
const GENERATED_OPENCODE_URL: &str = "http://127.0.0.1:4096";
const GENERATED_OPENCODE_MODEL: &str = "claude-sonnet-4-5";

impl Config {
    pub fn provider_entry(&self, kind: &str) -> Option<&ProviderEntry> {
        match kind {
            "claude" => self.provider.claude.as_ref(),
            "claude-cli" => self.provider.claude_code.as_ref(),
            "codex" => self.provider.codex.as_ref(),
            "codex-cli" => self.provider.codex_code.as_ref(),
            "strata" => self.provider.strata.as_ref(),
            "ollama" => self.provider.ollama.as_ref(),
            "opencode" | "opencode-go" => self.provider.opencode.as_ref(),
            "llama.cpp" => self.provider.llamacpp.as_ref(),
            _ => None,
        }
    }

    /// Effective group for a launch: CLI `--group` wins, else `[runtime] group`,
    /// else `None`. Empty strings are treated as unset.
    pub fn resolve_group(&self, cli_group: Option<&str>) -> Option<crate::id::GroupId> {
        cli_group
            .or(self.runtime.group.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| crate::id::GroupId(s.to_string()))
    }

    pub fn apply_overrides(&mut self, provider: Option<&str>, model: Option<&str>) {
        if let Some(p) = provider {
            self.provider.kind = p.to_string();
        }
        if let Some(m) = model {
            if let Some(entry) = self.provider_entry_mut(&self.provider.kind.clone()) {
                entry.model = Some(m.to_string());
            }
        }
    }

    pub fn apply_persona_overrides(&mut self, model: Option<&str>, temperature: Option<f32>) {
        let kind = self.provider.kind.clone();
        if let Some(entry) = self.provider_entry_mut(&kind) {
            if let Some(m) = model {
                entry.model = Some(m.to_string());
            }
            if let Some(t) = temperature {
                entry.temperature = Some(t);
            }
        }
    }

    fn provider_entry_mut(&mut self, kind: &str) -> Option<&mut ProviderEntry> {
        match kind {
            "claude" => Some(self.provider.claude.get_or_insert_with(Default::default)),
            "claude-cli" => Some(
                self.provider
                    .claude_code
                    .get_or_insert_with(Default::default),
            ),
            "codex" => Some(self.provider.codex.get_or_insert_with(Default::default)),
            "codex-cli" => Some(
                self.provider
                    .codex_code
                    .get_or_insert_with(Default::default),
            ),

            "strata" => Some(self.provider.strata.get_or_insert_with(Default::default)),
            "ollama" => Some(self.provider.ollama.get_or_insert_with(Default::default)),
            "opencode" | "opencode-go" => {
                Some(self.provider.opencode.get_or_insert_with(Default::default))
            }
            "llama.cpp" => Some(self.provider.llamacpp.get_or_insert_with(Default::default)),
            _ => None,
        }
    }

    pub fn registry_dir(&self) -> Result<PathBuf> {
        if !self.runtime.registry_dir.is_empty() {
            return expand_path(&self.runtime.registry_dir);
        }
        if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
            if !dir.is_empty() {
                return Ok(PathBuf::from(dir).join("agent-cli"));
            }
        }
        Ok(PathBuf::from("/tmp/agent-cli"))
    }

    pub fn log_dir(&self) -> Result<PathBuf> {
        expand_path(&self.runtime.log_dir)
    }

    pub fn agents_dir(&self) -> Result<PathBuf> {
        expand_path(&self.runtime.agents_dir)
    }

    /// When `provider.kind` is `"opencode-go"`, apply Go-specific defaults to
    /// the `[provider.opencode]` entry and normalize the kind to `"opencode"`.
    /// When the kind is not `"opencode-go"`, this is a no-op.
    ///
    /// Only what the user has not chosen is filled in. The local address and
    /// model of the generated file count as not chosen: they are there without
    /// the user's doing, and neither works with the Go endpoint.
    ///
    /// The Go endpoint serves open-weight models only — no `claude-*` id is
    /// available there (those live on `https://opencode.ai/zen/v1`), and their
    /// ids are published in OpenAI shape. `model` is one confirmed served by
    /// `GET https://opencode.ai/zen/go/v1/models` on 2026-09-13; the catalogue
    /// is the vendor's, so check that endpoint if a model error appears.
    pub fn apply_opencode_go_defaults(&mut self) {
        if self.provider.kind != "opencode-go" {
            return;
        }
        let entry = self.provider.opencode.get_or_insert_with(Default::default);
        entry.base_url.take_if(|url| *url == GENERATED_OPENCODE_URL);
        entry
            .model
            .take_if(|model| *model == GENERATED_OPENCODE_MODEL);
        if entry.base_url.is_none() {
            entry.base_url = Some("https://opencode.ai/zen/go/v1".to_string());
        }
        if entry.api.is_none() {
            entry.api = Some("openai".to_string());
        }
        if entry.model.is_none() {
            entry.model = Some("qwen3.8-max".to_string());
        }
        if entry.api_key_env.is_none() {
            entry.api_key_env = Some("OPENCODE_API_KEY".to_string());
        }
        self.provider.kind = "opencode".to_string();
    }

    /// When `provider.kind` is `"strata"`, fill the `[provider.strata]`
    /// table with Strata's defaults. The kind stays `"strata"` — the alias
    /// keeps its own name everywhere the kind is displayed (the startup
    /// banner, the registry, `/list`, selftest, provider errors) — and the
    /// codex provider is constructed from the strata slot instead. When the
    /// kind is not `"strata"`, this is a no-op.
    ///
    /// Strata (local OpenAI-compatible engine) connects with the same
    /// Chat Completions wire codex speaks, over its documented endpoint
    /// `http://127.0.0.1:8080/v1`, and needs no API key: the loopback
    /// server rejects nothing (`api_key_env` stays `None` unless
    /// `[provider.strata]` names one), and the model id is name-agnostic.
    pub fn apply_strata_defaults(&mut self) {
        if self.provider.kind != "strata" {
            return;
        }
        // The strata connection is built from `[provider.strata]` alone plus
        // the keyless strata defaults — never from a `[provider.codex]`
        // table the file happens to carry: an alias must not inherit the
        // other kind's key material (a codex config with `api_key_env` set
        // would otherwise turn the keyless alias into a doomed OpenAI call).
        let entry = self.provider.strata.get_or_insert_with(Default::default);
        if entry.base_url.is_none() {
            entry.base_url = Some("http://127.0.0.1:8080/v1".to_string());
        }
        if entry.model.is_none() {
            entry.model = Some("strata".to_string());
        }
        // `api_key_env` is never defaulted — the loopback endpoint needs
        // none, and a keyed exposure is opted into by naming an env var
        // explicitly in `[provider.strata]`.
    }
}

#[cfg(test)]
pub(crate) fn tests_default_config() -> &'static str {
    load::DEFAULT_CONFIG
}

/// The section of `kind` in example/config.example.toml with the settings of
/// `changes` laid over it, and `changes` alone. Where the example writes defaults
/// only, a backend has to treat both alike.
#[cfg(test)]
pub(crate) fn tests_example_entry(kind: &str, changes: &str) -> (ProviderEntry, ProviderEntry) {
    let example: toml::Value =
        toml::from_str(include_str!("../example/config.example.toml")).unwrap();
    let changes: toml::Value = toml::from_str(changes).unwrap();
    let section = example["provider"][kind].clone();
    (
        merge(section, changes.clone()).try_into().unwrap(),
        changes.try_into().unwrap(),
    )
}

#[cfg(test)]
mod tests;
