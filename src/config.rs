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

/// The API key of the backend `kind` in the variable `env`; `None` if it is not
/// set. The kinds whose requests go through the codex wire count a blank value
/// as not set, llama.cpp among them: a named variable without a key must not
/// become a request without one, and where the variable is named it is the
/// authentication the request carries — on that wire as on the anthropic one,
/// a start that reads a blank in it fails naming the variable, as it does for
/// `strata`.
///
/// A provider configured in a section of the user's own counts a blank value as
/// not set too, whichever of the two wires it speaks: its key is the
/// authentication it sends, so a variable the section names has to hold one. A
/// name that is neither a known kind nor the word of one of the wires — a
/// section's name, that is — counts a blank value as not set as well, for the
/// only ones that arrive under an unknown name are those configured sections.
pub fn api_key_from_env(kind: &str, env: &str) -> Option<String> {
    let key = std::env::var(env).ok()?;
    // The kinds of the codex wire count a blank value as not set, and so does
    // a provider configured in a section of the user's own: its name is no
    // kind of the program's, and its key is the authentication it sends, so a
    // variable the section names has to hold one. Every other kind takes the
    // value as it is, as it always has — `claude` among them, whose provider
    // reads the variable it names verbatim.
    let blank_counts_as_unset = match kind {
        "codex" | "strata" | "maya" | "coralbricks" | "llama.cpp" => true,
        other => !KNOWN_KINDS.contains(&other),
    };
    (!blank_counts_as_unset || !key.trim().is_empty()).then_some(key)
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

/// What an unset key means for a kind the table of [`BUILT_IN_DEFAULTS`]
/// serves from a section of its own.
pub(crate) struct BuiltInDefault {
    kind: &'static str,
    /// Which of the two request shapes the service speaks. Each of the four
    /// speaks the Chat Completions of [`Wire::OpenAi`]; the field is read the
    /// same way a configured section's `api` is.
    wire: Wire,
    model: &'static str,
    base_url: &'static str,
    /// `None`: no key is sent unless the section names a variable.
    api_key_env: Option<&'static str>,
    /// What to do with the `base_url` the section gives, if it gives one.
    /// `None` takes it as it is; [`AddressRule::AddV1`] puts `/v1` behind it
    /// when the address has no path of its own.
    address: Option<AddressRule>,
}

/// The one rule of an address, named per kind in the table: llama.cpp's
/// default address has no `/v1`, the codex wire appends only
/// `/chat/completions`, and the generated file writes the address without it.
/// A user who copied the file into `[provider."llama.cpp"]` would get a URL
/// the server does not serve, so an address **without a path** is given
/// `/v1` — the same URL `kind = "llama.cpp"` alone produces — and one with a
/// path (`http://127.0.0.1:8080/v1`, `https://host/v1/agent`) is kept as it is,
/// so no address is ever doubled (`…/v1/v1/...`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressRule {
    AddV1,
}

/// The kinds with their whole default: the wire, the model, the address, the
/// key variable and — where an address of the file has to be read again — the
/// address rule. `kind = "<kind>"` and `[provider."<kind>"]` build the same
/// provider as a section of the user's own does that names the same wire, so
/// the construction is the configured one throughout.
const BUILT_IN_DEFAULTS: &[BuiltInDefault] = &[
    // Local engine (github.com/Niko1221/Strata); takes any model name.
    BuiltInDefault {
        kind: "strata",
        wire: Wire::OpenAi,
        model: "strata",
        base_url: "http://127.0.0.1:8080/v1",
        api_key_env: None,
        address: None,
    },
    // Local engine (github.com/mw00/project-maya); takes any model name. The
    // port is that of Strata.
    BuiltInDefault {
        kind: "maya",
        wire: Wire::OpenAi,
        model: "maya",
        base_url: "http://127.0.0.1:8080/v1",
        api_key_env: None,
        address: None,
    },
    // Hosted service (coralbricks.ai). It refuses a request without a key, so
    // the variable has a default and has to be set.
    BuiltInDefault {
        kind: "coralbricks",
        wire: Wire::OpenAi,
        model: "coralbricks/glm-5.4-value",
        base_url: "https://inference.coralbricks.ai/v1",
        api_key_env: Some("CORALBRICKS_API_KEY"),
        address: None,
    },
    // llama.cpp server (https://github.com/ggerganov/llama.cpp). The
    // OpenAI-compatible path is `/v1/chat/completions`; the default address
    // has no `/v1` of its own, which is what [`AddressRule::AddV1`] keeps
    // working for a written address without a path.
    BuiltInDefault {
        kind: "llama.cpp",
        wire: Wire::OpenAi,
        model: "default",
        base_url: "http://127.0.0.1:8080",
        api_key_env: None,
        address: Some(AddressRule::AddV1),
    },
];

/// The defaults of `kind` on the table, `None` for a kind the table has none
/// of (a configured provider among them).
pub(crate) fn builtin_defaults(kind: &str) -> Option<&'static BuiltInDefault> {
    BUILT_IN_DEFAULTS.iter().find(|d| d.kind == kind)
}

/// A provider of the user's own, described by a section of the file, or one of
/// the four kinds on the table of [`BUILT_IN_DEFAULTS`] whose defaults are laid
/// over what the section leaves unset.
///
/// Its name is the name of the section — a free one for a section the program
/// holds no field for, the kind for one of the four — and it is the provider's
/// identity everywhere it is displayed. A section of the user's own has no
/// defaults of its own: `model` and `base_url` are required there, and the
/// construction fails naming the section and the key when one of them is absent.
#[derive(Debug, Clone)]
pub struct ConfiguredProvider {
    /// The name of the section, e.g. `"acme"` for `[provider.acme]`; for one of
    /// the four kinds of the table the kind itself (`"strata"`, `"llama.cpp"`,
    /// …). It is the provider's identity everywhere it is displayed.
    pub name: String,
    pub model: String,
    pub base_url: String,
    /// Which of the two request shapes the service speaks.
    pub wire: Wire,
    /// The variable that holds the key, when the section names one (or the
    /// kind's default names one).
    pub api_key_env: Option<String>,
    pub temperature: Option<f32>,
    /// Total HTTP request timeout in seconds, when the section writes one.
    pub request_timeout_secs: Option<u64>,
    /// The sampling keys of the openai wire, carried from the section so the
    /// request can hold each one only when it is written. The anthropic wire
    /// sends none of them.
    pub max_tokens: Option<u32>,
    pub top_k: Option<u32>,
    pub top_p: Option<f32>,
    pub min_p: Option<f32>,
    pub repeat_penalty: Option<f32>,
    pub repeat_last_n: Option<i32>,
    pub seed: Option<u64>,
}

/// The `base_url` the section and the default of its kind give. The rule of
/// the kind's address (see [`AddressRule::AddV1`]) applies to whatever the two
/// leave in the key, so a written address is read as the same one the kind
/// alone would produce. An address that ends at the host and port is the one
/// the rule reads again; anything after it — a path, a query, a fragment — is
/// what the section has written, and is kept as it is.
pub(crate) fn resolved_base_url(
    given: Option<&str>,
    default_base: &str,
    address: Option<AddressRule>,
) -> String {
    let mut base = given
        .map(str::to_string)
        .unwrap_or_else(|| default_base.to_string());
    if let Some(AddressRule::AddV1) = address {
        if base_ends_at_authority(&base) {
            base = format!("{}/v1", base.trim_end_matches('/'));
        }
    }
    base
}

/// Whether nothing follows the host and port: no path, query or fragment. The
/// address of the generated file is such an one, a trailing `/` included — the
/// host's own root, before the `/v1` is put behind it. A `?query` or `#fragment`
/// is what the section has written, as a path is, so the rule keeps its hands
/// off it and the `/v1` is not put behind either.
fn base_ends_at_authority(base: &str) -> bool {
    // A query or a fragment ends the address in parts of its own.
    if base.contains(['?', '#']) {
        return false;
    }
    let after_authority = base
        .trim_end_matches('/')
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(base);
    // What is left of the path: the authority ends at the first `/`.
    !after_authority.contains('/')
}

impl ConfiguredProvider {
    /// Build a configured provider from its section. `defaults` lays over what
    /// the section leaves unset: the wire, `model`, `base_url`, `api_key_env`
    /// — with the address read by the kind's rule (see
    /// [`resolved_base_url`]) — and nothing else. `None` for a section of the
    /// user's own, which asks for `api`, `model` and `base_url` itself and
    /// names every error by the section and the key it is about.
    pub fn from_section(name: &str, entry: &ProviderEntry) -> Result<Self> {
        let default = builtin_defaults(name);
        let section = format!("[provider.{name}]");
        let missing = |key: &str| AppError::config(format!(r#"{section} missing key "{key}""#));
        // A section of one of the four kinds stays that kind: the table gives
        // the wire. When the section names `api` itself, it has to name this
        // wire — any other word is an error that says which section, which
        // word and which wire. Without a default the word `api` alone decides,
        // as it always has for a section of the user's own.
        let wire = match default.map(|d| d.wire) {
            Some(expected) => {
                if let Some(word) = entry.api.as_deref().map(|w| w.trim().to_ascii_lowercase()) {
                    if word != wire_word(expected) {
                        return Err(AppError::config(format!(
                            r#"{section} api "{word}" is not "{}""#,
                            wire_word(expected)
                        )));
                    }
                }
                expected
            }
            None => {
                let word = entry
                    .api
                    .as_deref()
                    .ok_or_else(|| missing("api"))?
                    .trim()
                    .to_ascii_lowercase();
                match word.as_str() {
                    "openai" => Wire::OpenAi,
                    "anthropic" => Wire::Anthropic,
                    other => {
                        return Err(AppError::config(format!(
                            r#"{section} api "{other}" is not "openai" or "anthropic""#
                        )))
                    }
                }
            }
        };
        let model = match (entry.model.as_deref(), default) {
            (Some(m), _) => m.to_string(),
            (None, Some(d)) => d.model.to_string(),
            (None, None) => return Err(missing("model")),
        };
        let base_url = match (entry.base_url.as_deref(), default) {
            // The rule of the kind's address applies to what the section
            // writes and to what the table leaves in the key, so the address
            // `kind = "<kind>"` alone produces is the one a written address of
            // the same shape resolves to.
            (Some(b), _) => resolved_base_url(Some(b), "", default.and_then(|d| d.address)),
            (None, Some(d)) => resolved_base_url(None, d.base_url, d.address),
            (None, None) => return Err(missing("base_url")),
        };
        // The key the section sends is the authentication it sends, so on the
        // wire that needs one the section has to name the variable itself: the
        // built-in default of the `claude` kind is the key of Anthropic's own
        // service and must not reach a section that names another address.
        // (`from_section` is only asked about sections below `[provider]`; the
        // kinds keep their defaults wherever their entries are built.)
        if wire == Wire::Anthropic && entry.api_key_env.is_none() {
            return Err(missing("api_key_env"));
        }
        Ok(Self {
            name: name.to_string(),
            model,
            base_url,
            wire,
            api_key_env: entry
                .api_key_env
                .clone()
                .or_else(|| default.and_then(|d| d.api_key_env).map(str::to_string)),
            temperature: entry.temperature,
            request_timeout_secs: entry.request_timeout_secs,
            max_tokens: entry.max_tokens,
            top_k: entry.top_k,
            top_p: entry.top_p,
            min_p: entry.min_p,
            repeat_penalty: entry.repeat_penalty,
            repeat_last_n: entry.repeat_last_n,
            seed: entry.seed,
        })
    }
}

/// The word `api` names [`Wire`] by.
fn wire_word(wire: Wire) -> &'static str {
    match wire {
        Wire::OpenAi => "openai",
        Wire::Anthropic => "anthropic",
    }
}

/// The request shape of a configured provider, named by its `api` key. No new
/// wire is spoken: "openai" is the Chat Completions of `CodexProvider`,
/// "anthropic" the Messages of `ClaudeProvider`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wire {
    /// OpenAI Chat Completions (`{base}/chat/completions`, `Bearer` key),
    /// the wire of "codex" and its kinds.
    OpenAi,
    /// Anthropic Messages (`{base}/v1/messages`, `x-api-key` key), the wire
    /// of "claude".
    Anthropic,
}

/// What a name below `[provider]` stands for, decided by [`Config::resolve_kind`].
#[derive(Debug)]
pub enum ResolvedKind {
    /// A kind the program knows, named by its field of
    /// [`crate::config::ProviderRoot`]. Four of the kinds — those on the table
    /// of [`BUILT_IN_DEFAULTS`] — answer as [`ResolvedKind::Configured`] all
    /// the same, and the word travels with them wherever they are shown.
    Known(&'static str),
    /// A provider described by one section of the file: one of the user's own,
    /// or one of the four kinds with the defaults of the table laid over what
    /// the section leaves unset.
    Configured(ConfiguredProvider),
}

/// The kinds of a configured provider and the names they go by.
const KNOWN_KINDS: &[&str] = &[
    "claude",
    "claude-cli",
    "codex",
    "codex-cli",
    "strata",
    "maya",
    "coralbricks",
    "ollama",
    "opencode",
    "opencode-go",
    "llama.cpp",
];

impl Config {
    /// What `kind` names: a kind the program knows, or a provider of the
    /// user's own from a section of its own below `[provider]`.
    ///
    /// A **configured** provider is a section the program holds no field for (it
    /// stays in `extras`) and that names its wire in the key `api`. Without
    /// `api` the section stays what it has always been: kept, with no effect.
    /// This is the only place that knows that rule; `ai::build` and
    /// `provider_entry` ask here. The key `api` alone decides: a section whose
    /// other keys are missing or of the wrong type answers as a provider of the
    /// user's own all the same, and [`ConfiguredProvider::from_section`] is
    /// where its error is told.
    ///
    /// One of the four kinds on the table of [`BUILT_IN_DEFAULTS`] is answered
    /// as [`ResolvedKind::Configured`] too: its section is taken as it stands,
    /// and the table lays its defaults over what the section leaves unset, so
    /// the kinds are built by the configured construction — with `kind` alone,
    /// i.e. no section at all, answering from the table's defaults alone.
    pub fn resolve_kind(&self, kind: &str) -> Option<ResolvedKind> {
        if let Some(canonical) = KNOWN_KINDS.iter().find(|k| **k == kind) {
            if builtin_defaults(canonical).is_none() {
                return Some(ResolvedKind::Known(canonical));
            }
            // One of the four: the section as it stands, with the defaults of
            // the table laid over what it leaves unset — a missing section
            // leaves everything unset, so the kind alone answers as well.
            return Some(self.resolve_table_kind(canonical));
        }
        // The rule: the key `api` alone makes an unknown section a provider.
        let entry = self.provider.configured.get(kind)?;
        let entry = entry.entry()?;
        Some(ResolvedKind::Configured(
            ConfiguredProvider::from_section(kind, entry).ok()?,
        ))
    }

    /// One of the four kinds on the table: its provider, built from the
    /// section — a missing one stands in as an empty one, so `kind = "strata"`
    /// alone answers from the defaults of the table — and the defaults laid
    /// over what the section leaves unset. The construction has nothing left
    /// to ask for, so it answers for the kind whichever section the file holds;
    /// the one word it refuses (`api` naming the other wire) is told where the
    /// build is asked for, in [`try_resolve_kind`], which falls back to
    /// [`ResolvedKind::Known`] to keep the name answering for itself.
    fn resolve_table_kind(&self, kind: &str) -> ResolvedKind {
        let entry = self.provider_entry(kind).cloned().unwrap_or_default();
        match ConfiguredProvider::from_section(kind, &entry) {
            Ok(provider) => ResolvedKind::Configured(provider),
            Err(_) => ResolvedKind::Known(
                KNOWN_KINDS
                    .iter()
                    .find(|k| **k == kind)
                    .copied()
                    .unwrap_or_default(),
            ),
        }
    }

    /// [`Config::resolve_kind`] with its errors, plus today's error for a name
    /// nothing in the configuration answers for: the message also says what a
    /// section of the user's own needs, instead of only "unknown kind".
    ///
    /// A kind on the table is asked here before anything else, even where
    /// [`Config::resolve_kind`] fell back to [`ResolvedKind::Known`], which it
    /// does when the construction refused the section — `api` naming the other
    /// wire being the one word it refuses. The refusal is what the caller is
    /// told, by the section, the word and the wire of the kind.
    pub fn try_resolve_kind(&self, kind: &str) -> Result<ResolvedKind> {
        if builtin_defaults(kind).is_some() {
            let entry = self.provider_entry(kind).cloned().unwrap_or_default();
            return ConfiguredProvider::from_section(kind, &entry).map(ResolvedKind::Configured);
        }
        match self.resolve_kind(kind) {
            Some(resolved) => Ok(resolved),
            None => match self.provider.configured.get(kind) {
                Some(ConfiguredSection::Read(entry)) => {
                    ConfiguredProvider::from_section(kind, entry).map(ResolvedKind::Configured)
                }
                Some(ConfiguredSection::Misread(error)) => {
                    Err(AppError::config(format!("[provider.{kind}]: {error}")))
                }
                _ => Err(AppError::provider(
                    kind,
                    format!(
                        "unknown provider kind; a section [provider.{kind}] below [provider] \
                         with the key \"api\" would name a provider of your own"
                    ),
                )),
            },
        }
    }
    pub fn provider_entry(&self, kind: &str) -> Option<&ProviderEntry> {
        match kind {
            "claude" => self.provider.claude.as_ref(),
            "claude-cli" => self.provider.claude_code.as_ref(),
            "codex" => self.provider.codex.as_ref(),
            "codex-cli" => self.provider.codex_code.as_ref(),
            "strata" => self.provider.strata.as_ref(),
            "maya" => self.provider.maya.as_ref(),
            "coralbricks" => self.provider.coralbricks.as_ref(),
            "ollama" => self.provider.ollama.as_ref(),
            "opencode" | "opencode-go" => self.provider.opencode.as_ref(),
            "llama.cpp" => self.provider.llamacpp.as_ref(),
            other => self.configured_entry(other),
        }
    }

    /// The section of a configured provider, so that what acts on the selected
    /// kind (`--model`, the persona, the doctor) acts on its section: it has to
    /// answer for its own name as the known kinds answer for theirs. No other
    /// unknown section does anything — `extras` stays what it has always been.
    fn configured_entry(&self, kind: &str) -> Option<&ProviderEntry> {
        self.provider
            .configured
            .get(kind)
            .and_then(ConfiguredSection::entry)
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
            "maya" => Some(self.provider.maya.get_or_insert_with(Default::default)),
            "coralbricks" => Some(
                self.provider
                    .coralbricks
                    .get_or_insert_with(Default::default),
            ),
            "ollama" => Some(self.provider.ollama.get_or_insert_with(Default::default)),
            "opencode" | "opencode-go" => {
                Some(self.provider.opencode.get_or_insert_with(Default::default))
            }
            "llama.cpp" => Some(self.provider.llamacpp.get_or_insert_with(Default::default)),
            other => self
                .provider
                .configured
                .get_mut(other)
                .and_then(ConfiguredSection::entry_mut),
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

    /// When `provider.kind` is one of [`BUILT_IN_DEFAULTS`], fill what is unset
    /// in its section from the table. The kind stays as it is, so it keeps its
    /// own name everywhere it is displayed (the startup banner, the registry,
    /// `/list`, selftest, provider errors). For any other kind — a configured
    /// provider among them, which holds no defaults of its own — this is a
    /// no-op.
    pub fn apply_codex_wire_defaults(&mut self) {
        let kind = self.provider.kind.clone();
        if let Some((_, filled)) = self.codex_wire_entry(&kind) {
            if let Some(entry) = self.provider_entry_mut(&kind) {
                *entry = filled;
            }
        }
    }

    /// The label and the section of `kind`, one of [`BUILT_IN_DEFAULTS`], with
    /// its defaults filled in. `None` for any other kind.
    ///
    /// Built from the section of the kind alone, never from `[provider.codex]`
    /// or that of another kind: the key of one service must not reach another.
    /// The address is read by the kind's rule (see [`resolved_base_url`]), so
    /// the `base_url` the generated file and the documents write — llama.cpp's
    /// without its `/v1` — lands in the section as the same address the kind
    /// alone would produce.
    pub fn codex_wire_entry(&self, kind: &str) -> Option<(String, ProviderEntry)> {
        let defaults = builtin_defaults(kind)?;
        let section = self.provider_entry(kind);
        let base_url = resolved_base_url(
            section.and_then(|e| e.base_url.as_deref()),
            defaults.base_url,
            defaults.address,
        );
        let mut entry = section.cloned().unwrap_or_default();
        entry
            .model
            .get_or_insert_with(|| defaults.model.to_string());
        entry.base_url = Some(base_url);
        if entry.api_key_env.is_none() {
            entry.api_key_env = defaults.api_key_env.map(str::to_string);
        }
        Some((defaults.kind.to_string(), entry))
    }

    #[cfg(test)]
    fn apply_strata_defaults(&mut self) {
        self.apply_codex_wire_defaults();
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
#[cfg(test)]
mod tests_configured;
