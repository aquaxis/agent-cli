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
    pub client: reqwest::Client,
    pub context: ProviderContext,
    /// The configured kind this provider serves. The codex wire backs
    /// `"codex"` and the kinds with a section of their own (`"strata"`,
    /// `"maya"`, `"coralbricks"`), and the provider reports which one the
    /// user actually configured, so banner rows, registry entries and
    /// diagnostics name it truthfully. A provider configured in a section
    /// of the user's own reports the section's name, which is known to this
    /// process only as a name, hence the `String`.
    kind_label: String,
}

impl CodexProvider {
    pub fn from_config(cfg: &Config, source: &ConfigSource) -> Result<Self> {
        // Every kind on this wire is served from its own section with its own
        // defaults, and keeps its name as the label.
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
        Self::from_parts_with_source(kind_label, entry, source)
    }

    /// Build the provider from a whole section under a name. This is the one
    /// constructor with the rule of the wire; `from_config` only decides which
    /// section and which name the selected kind answers for. A configured
    /// provider of the user's own arrives here with its section and the name it
    /// goes by.
    pub fn from_parts(label: String, entry: ProviderEntry) -> Result<Self> {
        Self::from_parts_with_source(label, entry, &ConfigSource::default())
    }

    /// [`CodexProvider::from_parts`] with the configuration file named in
    /// the diagnostics.
    pub(crate) fn from_parts_with_source(
        label: String,
        entry: ProviderEntry,
        source: &ConfigSource,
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
            client,
            context,
            kind_label: label,
        })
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
mod tests {
    use super::*;
    use crate::ai::ProviderEvent;

    fn collect(frames: &[&str]) -> Vec<ProviderEvent> {
        let mut state = OpenAiParseState::default();
        let mut out = Vec::new();
        for f in frames {
            let outcome = handle_codex_frame(f, &mut state);
            out.extend(outcome.events);
            if outcome.done {
                break;
            }
        }
        out
    }

    #[test]
    fn parses_text_chunks_then_done() {
        let evs = collect(&[
            r#"{"choices":[{"delta":{"content":"Hello"}}]}"#,
            r#"{"choices":[{"delta":{"content":", world"}}]}"#,
            "[DONE]",
        ]);
        let mut combined = String::new();
        let mut saw_done = false;
        for ev in evs {
            match ev {
                ProviderEvent::Text { delta } => combined.push_str(&delta),
                ProviderEvent::Done => saw_done = true,
                _ => {}
            }
        }
        assert_eq!(combined, "Hello, world");
        assert!(saw_done);
    }

    #[test]
    fn parses_streamed_tool_call_and_finish_reason() {
        let evs = collect(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"id":"call_1","function":{"name":"shell","arguments":"{\"cmd\":"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"function":{"arguments":"\"ls\"}"}}]}}]}"#,
            r#"{"choices":[{"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ]);
        let tool = evs.iter().find_map(|e| {
            if let ProviderEvent::ToolUse { id, name, args } = e {
                Some((id.clone(), name.clone(), args.clone()))
            } else {
                None
            }
        });
        let (id, name, args) = tool.expect("tool_use missing");
        assert_eq!(id, "call_1");
        assert_eq!(name, "shell");
        assert_eq!(args.get("cmd").and_then(|v| v.as_str()), Some("ls"));
    }

    #[test]
    fn flushes_pending_tool_on_done_marker() {
        // Emit tool_use even in the edge case where [DONE] arrives without a finish_reason
        let evs = collect(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"id":"call_x","function":{"name":"fs_read","arguments":"{}"}}]}}]}"#,
            "[DONE]",
        ]);
        let has_tool = evs
            .iter()
            .any(|e| matches!(e, ProviderEvent::ToolUse { name, .. } if name == "fs_read"));
        assert!(has_tool);
    }

    #[test]
    fn invalid_json_is_silently_skipped() {
        let mut state = OpenAiParseState::default();
        let outcome = handle_codex_frame("not-json", &mut state);
        assert!(outcome.events.is_empty());
        assert!(!outcome.done);
    }

    fn provider_from(toml_src: &str) -> CodexProvider {
        let cfg: Config = toml::from_str(toml_src).unwrap();
        CodexProvider::from_config(&cfg, &ConfigSource::default()).unwrap()
    }

    /// Accept one HTTP request on an ephemeral port and return its header
    /// block — the only way to prove a negative about what the client sends.
    fn capture_one_request(listener: std::net::TcpListener) -> std::thread::JoinHandle<String> {
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let raw = String::from_utf8_lossy(&buf[..n]).to_string();
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n");
            let _ = stream.flush();
            raw
        })
    }

    fn user_msg(text: &str) -> Message {
        Message::User {
            content: text.to_string(),
        }
    }

    #[test]
    fn missing_api_key_error_exists_only_when_api_key_env_is_configured() {
        // No `api_key_env` => keyless: construction succeeds even though no
        // env var exists, with no key material and no default key env implied.
        std::env::remove_var("OPENAI_API_KEY");
        let p = provider_from("[provider]\nkind = \"codex\"\n\n[provider.codex]\n");
        assert!(p.api_key.is_none(), "no api_key_env means no key");
        // `api_key_env` configured but its variable unset => the construction
        // error, verbatim (a typo'd env name must not become a silent open).
        let src_missing = "[provider]\nkind = \"codex\"\n\n[provider.codex]\napi_key_env = \"AGENT_CLI_NO_SUCH_VAR\"\n";
        let cfg: Config = toml::from_str(src_missing).unwrap();
        let outcome = CodexProvider::from_config(&cfg, &ConfigSource::default());
        let err = match outcome {
            Ok(_) => panic!("configured-unset key must abort construction"),
            Err(e) => e.to_string(),
        };
        assert!(
            err.contains("env var AGENT_CLI_NO_SUCH_VAR not set"),
            "configured-unset key must still abort: {err}"
        );
    }

    #[test]
    fn maya_and_coralbricks_with_an_unset_variable_are_not_built() {
        for kind in ["maya", "coralbricks"] {
            let cfg: Config = toml::from_str(&format!(
                "[provider]\nkind = \"{kind}\"\n[provider.{kind}]\napi_key_env = \"AGENT_CLI_NO_SUCH_VAR\"\n"
            ))
            .unwrap();
            let err = match CodexProvider::from_config(&cfg, &ConfigSource::default()) {
                Ok(_) => panic!("{kind}: a missing key must abort construction"),
                Err(e) => e.to_string(),
            };
            assert!(
                err.contains(kind) && err.contains("env var AGENT_CLI_NO_SUCH_VAR not set"),
                "{err}"
            );
        }
    }

    #[test]
    fn a_blank_key_counts_as_not_set() {
        for (at, blank) in ["", " \t\n"].into_iter().enumerate() {
            let env = format!("AGENT_CLI_TEST_BLANK_KEY_{at}");
            std::env::set_var(&env, blank);
            let build = |kind: &str| {
                let cfg: Config = toml::from_str(&format!(
                    "[provider]\nkind = \"{kind}\"\n[provider.{kind}]\napi_key_env = \"{env}\"\n"
                ))
                .unwrap();
                CodexProvider::from_config(&cfg, &ConfigSource::default())
            };
            for kind in ["codex", "strata", "maya", "coralbricks"] {
                let err = match build(kind) {
                    Ok(_) => panic!("{kind}: {blank:?} is no key"),
                    Err(e) => e.to_string(),
                };
                let expected = format!("env var {env} not set");
                assert!(err.contains(kind) && err.contains(&expected), "{err}");
            }
        }
    }

    #[test]
    fn strata_configured_reports_strata_everywhere_codex_reports_codex() {
        // The alias keeps its own name on every surface that shows a kind:
        // the provider's identity (`name()`), the codex wire's stream-error
        // message, and its HTTP-error prefix. Only the kind configured in
        // the file may appear there — never the internal backing provider's.
        let strata = provider_from("[provider]\nkind = \"strata\"\n\n[provider.strata]\n");
        assert_eq!(strata.name(), "strata");
        let mid = crate::ai::stream_mid_body(strata.name(), strata.model(), "err");
        assert!(
            mid.contains("provider strata,"),
            "stream errors must name the configured kind: {mid}"
        );
        let codex = provider_from("[provider]\nkind = \"codex\"\n\n[provider.codex]\n");
        assert_eq!(codex.name(), "codex");
    }

    #[tokio::test]
    async fn keyless_codex_sends_no_authorization_and_keyed_does() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let captured = capture_one_request(listener);
        let p = provider_from(&format!(
            "[provider]\nkind = \"codex\"\n\n[provider.codex]\nbase_url = \"http://127.0.0.1:{port}/v1\"\n"
        ));
        // The canned reply is not a valid SSE stream, so the call ends after
        // the header block — whose contents are what this pin is about.
        let _ = p.complete_stream(&[user_msg("hi")], &[]).await;
        let raw = captured.join().unwrap().to_ascii_lowercase();
        assert!(
            raw.contains("post /v1/chat/completions"),
            "unexpected request line: {raw}"
        );
        assert!(
            !raw.contains("authorization:"),
            "keyless codex must not send an authorization header: {raw}"
        );
    }

    #[tokio::test]
    async fn keyed_codex_sends_the_bearer_header() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let captured = capture_one_request(listener);
        // The key is resolved at construction, so the variable must exist
        // before the provider is built.
        std::env::set_var("AGENT_CLI_TEST_KEY_ENV", "strata-pin-key");
        let p = provider_from(&format!(
            "[provider]\nkind = \"codex\"\n\n[provider.codex]\nbase_url = \"http://127.0.0.1:{port}/v1\"\napi_key_env = \"AGENT_CLI_TEST_KEY_ENV\"\n"
        ));
        let _ = p.complete_stream(&[user_msg("hi")], &[]).await;
        std::env::remove_var("AGENT_CLI_TEST_KEY_ENV");
        let raw = captured.join().unwrap();
        let lower = raw.to_ascii_lowercase();
        assert!(
            lower.contains("authorization: bearer strata-pin-key"),
            "keyed codex must keep the bearer header on the wire: {raw}"
        );
    }
}
