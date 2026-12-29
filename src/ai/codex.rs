use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::ai::openai_chat::{handle_openai_frame, to_plain_openai_messages, OpenAiParseState};
use crate::ai::stream::{sse_events, FrameOutcome};
use crate::ai::tool_bridge::to_openai_tools;
use crate::ai::{
    Capabilities, EventStream, Message, Provider, ProviderContext, ProviderError, ToolSpec,
};
use crate::config::{api_key_from_env, Config, ConfigSource, ProviderEntry};
use crate::error::{AppError, Result};

pub struct CodexProvider {
    /// Key material for the `Authorization: Bearer` header, resolved at
    /// construction. `None` means a keyless connection: no `api_key_env`
    /// is configured and the kind has no default for it, so no auth header
    /// is sent at all (a keyless backend such as the Strata engine, or any
    /// OpenAI-compatible server without authentication). A *configured* `api_key_env` whose variable is
    /// missing still fails construction with the missing-key error.
    pub api_key: Option<String>,
    pub base_url: String,
    pub model: String,
    pub temperature: Option<f32>,
    /// The sampling keys of this wire, from the section: each is written into
    /// the request body only when it is set, under the name the llama.cpp
    /// server takes (an absent key is omitted so the server applies its own
    /// default). The other backends on the wire are the kinds
    /// `strata`, `maya` and `coralbricks`, which hold these fields in
    /// their sections as well.
    pub max_tokens: Option<u32>,
    pub top_k: Option<u32>,
    pub top_p: Option<f32>,
    pub min_p: Option<f32>,
    pub repeat_penalty: Option<f32>,
    pub repeat_last_n: Option<i32>,
    pub seed: Option<u64>,
    pub client: reqwest::Client,
    pub context: ProviderContext,
    /// The configured kind this provider serves. `"codex"` with its section;
    /// a provider configured in a section of the user's own — one of the four
    /// kinds included, whose section `Config::resolve_kind` has filled with
    /// the defaults of the table — with its name, which is known to this
    /// process only as a name, hence the `String`.
    kind_label: String,
    /// Whether the sampling keys of the section ride the body. The configured
    /// construction sets it for a section of the user's own and for each of
    /// the four kinds; the kind `codex`, the last one `from_config` serves on
    /// this wire, does not forward them and keeps the body it has always
    /// sent (`max_tokens` of `[provider.codex]` is read by nothing at all).
    sampling_keys: bool,
}

impl CodexProvider {
    pub fn from_config(cfg: &Config, source: &ConfigSource) -> Result<Self> {
        Self::from_codex_config(cfg, source)
    }

    /// Build the provider from a whole section under a name. This is the one
    /// constructor with the rule of the wire; `from_config` only decides which
    /// section and which name the selected kind answers for. A configured
    /// provider of the user's own arrives here with its section and the name it
    /// goes by, and the configuration file named in the diagnostics.
    ///
    /// The sampling keys of the section ride along: the configured
    /// construction is the only caller that serves kinds or sections the
    /// llama.cpp keys are told of. `from_config`, left with `codex` alone,
    /// builds through [`Self::from_codex_config`], which turns them off.
    pub(crate) fn from_parts_with_source(
        label: String,
        entry: ProviderEntry,
        source: &ConfigSource,
    ) -> Result<Self> {
        Self::from_parts_sending_sampling_keys(label, entry, source, true)
    }

    /// [`Self::from_parts_with_source`] with the sampling keys turned off.
    /// The kind `codex`, the one `from_config` is left to serve, asks here: its
    /// body keeps the shape v0.80.0 sent — `model`, `stream`, `messages`,
    /// `tools` and the `temperature` when written — so the seven sampling keys
    /// of its section stay out of it, `max_tokens` included (nothing on this
    /// wire reads `[provider.codex] max_tokens`).
    fn from_codex_config(cfg: &Config, source: &ConfigSource) -> Result<Self> {
        // The only kind this constructor is left to serve: its section, under
        // its own name. The four kinds whose defaults live in the table of
        // built-in defaults are built by the configured construction (see
        // `ai::build`), which arrives here through `from_parts`.
        let (kind_label, entry) = match cfg.codex_wire_entry(&cfg.provider.kind) {
            Some(own) => own,
            None => (
                "codex".to_string(),
                cfg.provider
                    .codex
                    .clone()
                    .ok_or_else(|| AppError::provider("codex", "[provider.codex] missing"))?,
            ),
        };
        Self::from_parts_sending_sampling_keys(kind_label, entry, source, false)
    }

    /// The one constructor that fills the fields, with the sampling keys of
    /// the section told to ride the body or not.
    fn from_parts_sending_sampling_keys(
        label: String,
        entry: ProviderEntry,
        source: &ConfigSource,
        sampling_keys: bool,
    ) -> Result<Self> {
        // Keyless when there is NO `api_key_env`, neither written nor a default
        // of the kind: no header is sent. A configured variable that is unset
        // or blank is the missing-key construction error.
        let api_key = match &entry.api_key_env {
            None => None,
            Some(env) => Some(api_key_from_env(&label, env).ok_or_else(|| {
                ProviderError::new(label.clone())
                    .with_body(format!("env var {env} not set"))
                    .with_context(&ProviderContext::new(source, Some(env.clone()), None))
                    .into_app_error()
            })?),
        };
        let context = ProviderContext::new(source, entry.api_key_env.clone(), api_key.as_deref());
        let base_url = entry
            .base_url
            .clone()
            .unwrap_or_else(|| "https://api.openai.com/v1".to_string());
        let model = entry.model.clone().unwrap_or_else(|| "gpt-4.1".to_string());
        // See ollama.rs — default 900s for streaming reasoning models.
        let client_timeout = entry.request_timeout_secs.unwrap_or(900);
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(client_timeout))
            .build()?;
        Ok(Self {
            api_key,
            base_url,
            model,
            temperature: entry.temperature,
            max_tokens: entry.max_tokens,
            top_k: entry.top_k,
            top_p: entry.top_p,
            min_p: entry.min_p,
            repeat_penalty: entry.repeat_penalty,
            repeat_last_n: entry.repeat_last_n,
            seed: entry.seed,
            client,
            context,
            kind_label: label,
            sampling_keys,
        })
    }

    /// The body of the request, from the history and the tools: each sampling
    /// key is written only when it is set — an absent key is omitted, so the
    /// server applies its own default — while the keys the wire is named for
    /// (`model`, `stream`, `messages`, `tools`) are always there. Which keys
    /// come into the question at all says `sampling_keys`: the kind `codex`
    /// sends the temperature alone (see `from_codex_config`), a section the
    /// configured construction carries sends the ones it wrote.
    fn build_body(&self, messages: &[Message], tools: &[ToolSpec]) -> Value {
        let mut body = json!({
            "model": self.model,
            "stream": true,
            "messages": to_plain_openai_messages(messages),
        });
        if !tools.is_empty() {
            body["tools"] = Value::Array(to_openai_tools(tools));
        }
        if let Some(t) = self.temperature {
            body["temperature"] = json!(t);
        }
        if self.sampling_keys {
            if let Some(v) = self.max_tokens {
                body["max_tokens"] = json!(v);
            }
            if let Some(v) = self.top_k {
                body["top_k"] = json!(v);
            }
            if let Some(v) = self.top_p {
                body["top_p"] = json!(v);
            }
            if let Some(v) = self.min_p {
                body["min_p"] = json!(v);
            }
            if let Some(v) = self.repeat_penalty {
                body["repeat_penalty"] = json!(v);
            }
            if let Some(v) = self.repeat_last_n {
                body["repeat_last_n"] = json!(v);
            }
            if let Some(v) = self.seed {
                body["seed"] = json!(v);
            }
        }
        body
    }
}

#[async_trait]
impl Provider for CodexProvider {
    fn name(&self) -> &str {
        &self.kind_label
    }

    /// The client names its total timeout in its own debug output, which is
    /// what a test asks for: no request has to go out for it.
    fn client_debug(&self) -> String {
        format!("{:?}", self.client)
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            streaming: true,
            tool_use: true,
            thinking: false,
        }
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn turn_can_move(&self) -> bool {
        true
    }

    async fn complete_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<EventStream<'_>> {
        let body = self.build_body(messages, tools);
        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));
        let request = self
            .client
            .post(url)
            .header("content-type", "application/json");
        // No `api_key_env` configured => a keyless endpoint (e.g. a local
        // Strata or Maya engine): no Authorization header at all. A configured
        // env var keeps the missing-key construction error and the bearer
        // header.
        let request = if let Some(key) = &self.api_key {
            request.bearer_auth(key)
        } else {
            request
        };
        let label = self.kind_label.as_str();
        let resp = ensure_success!(
            request.json(&body).send().await?,
            "agent_cli::ai::codex",
            label,
            &self.context
        )?;
        let mut state = OpenAiParseState::new(self.kind_label.clone());
        Ok(sse_events(
            resp.bytes_stream(),
            &self.kind_label,
            &self.model,
            move |frame| match frame {
                Some(frame) => handle_codex_frame(frame, &mut state),
                None => state.body_ended(),
            },
        ))
    }
}

/// Pure function to interpret a single Chat Completions SSE frame (no
/// `reasoning_content` handling on this wire).
pub(crate) fn handle_codex_frame(frame: &str, state: &mut OpenAiParseState) -> FrameOutcome {
    handle_openai_frame(frame, state, false)
}

#[cfg(test)]
#[path = "../../tests/unit/ai/codex.rs"]
mod tests;
