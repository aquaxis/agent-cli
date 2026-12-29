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

/// A chunk with an empty `content` adds no text, so a stream of empty
/// deltas is no answer of its own. (Carried over from the llama.cpp
/// provider, which shared this parser: the two frames go through the same
/// `openai_chat` handler.)
#[test]
fn empty_content_chunks_are_ignored() {
    let evs = collect(&[
        r#"{"choices":[{"delta":{"content":""}}]}"#,
        r#"{"choices":[{"delta":{"content":"ok"}}]}"#,
    ]);
    let texts: Vec<_> = evs
        .iter()
        .filter_map(|e| {
            if let ProviderEvent::Text { delta } = e {
                Some(delta.clone())
            } else {
                None
            }
        })
        .collect();
    assert_eq!(texts, vec!["ok".to_string()]);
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

// ── The sampling keys of the wire, from the section ──────────────────────
// (`src/ai/llamacpp.rs` carried them before the provider was folded into
// this one; the bodies these tests ask for are the same on the wire, so
// they live here now, asked through `build_body`. Who sends them is the
// matter of the flag: `from_config` serves the kind `codex` alone, which
// keeps the body it has always sent, so the tests build through
// `from_parts_with_source`, the constructor of the wire a configured
// provider and each of the four kinds arrive at.)

/// A bare provider with no sampling key set, then `tweak` sets the ones a
/// body test needs.
fn bare_provider(tweak: impl FnOnce(&mut CodexProvider)) -> CodexProvider {
    let entry = ProviderEntry::default();
    let mut p =
        CodexProvider::from_parts_with_source("codex".to_string(), entry, &ConfigSource::default())
            .unwrap();
    p.max_tokens = None;
    p.top_k = None;
    p.top_p = None;
    p.min_p = None;
    p.repeat_penalty = None;
    p.repeat_last_n = None;
    p.seed = None;
    tweak(&mut p);
    p
}

fn one_user() -> Vec<Message> {
    vec![Message::User {
        content: "hi".to_string(),
    }]
}

/// With no sampling key set, the body carries only the base keys — no
/// `temperature` and no sampling key — i.e. the body of a request the
/// provider put on the line before these fields reached this wire.
#[test]
fn build_body_omits_unset_sampling_fields() {
    let p = bare_provider(|_| {});
    let body = p.build_body(&one_user(), &[]);
    let obj = body.as_object().unwrap();
    assert_eq!(obj.get("model").and_then(|v| v.as_str()), Some("gpt-4.1"));
    assert_eq!(obj.get("stream").and_then(|v| v.as_bool()), Some(true));
    assert!(obj.contains_key("messages"));
    for k in [
        "temperature",
        "max_tokens",
        "top_k",
        "top_p",
        "min_p",
        "repeat_penalty",
        "repeat_last_n",
        "seed",
        "tools",
    ] {
        assert!(!obj.contains_key(k), "unset field `{k}` must be omitted");
    }
}

/// Each set sampling key is forwarded under its server field name with the
/// configured value (the `-n 1024`, `--repeat-penalty 1.05`, `--top_k 80`
/// case, plus the rest).
#[test]
fn build_body_forwards_set_sampling_fields() {
    let p = bare_provider(|p| {
        p.temperature = Some(0.2);
        p.max_tokens = Some(1024);
        p.top_k = Some(80);
        p.top_p = Some(0.95);
        p.min_p = Some(0.05);
        p.repeat_penalty = Some(1.05);
        p.repeat_last_n = Some(64);
        p.seed = Some(7);
    });
    let body = p.build_body(&one_user(), &[]);
    // Integer fields compare exactly; float fields are compared against the
    // same f32 widening the serializer applies (avoids f32→f64 precision
    // noise, e.g. 0.2_f32 serializing as 0.20000000298…).
    assert_eq!(body["max_tokens"], json!(1024));
    assert_eq!(body["top_k"], json!(80));
    assert_eq!(body["repeat_last_n"], json!(64));
    assert_eq!(body["seed"], json!(7));
    assert_eq!(body["temperature"], json!(0.2_f32));
    assert_eq!(body["top_p"], json!(0.95_f32));
    assert_eq!(body["min_p"], json!(0.05_f32));
    assert_eq!(body["repeat_penalty"], json!(1.05_f32));
}

/// The flag the two constructors differ in: `codex`, through `from_config`,
/// sends none of the seven even where its section writes them all; a
/// provider built by the configured construction sends the ones its
/// section wrote.
#[test]
fn from_config_sends_no_sampling_key_and_the_configured_construction_does() {
    let written = "max_tokens = 1024\ntemperature = 0.2\ntop_k = 80\ntop_p = 0.95\n\
                       min_p = 0.05\nrepeat_penalty = 1.05\nrepeat_last_n = 64\nseed = 7\n";
    let codex: Config = toml::from_str(&format!(
        "[provider]\nkind = \"codex\"\n\n[provider.codex]\n{written}"
    ))
    .unwrap();
    let body = CodexProvider::from_config(&codex, &ConfigSource::default())
        .unwrap()
        .build_body(&one_user(), &[]);
    for k in [
        "max_tokens",
        "top_k",
        "top_p",
        "min_p",
        "repeat_penalty",
        "repeat_last_n",
        "seed",
    ] {
        assert!(body.get(k).is_none(), "`codex` sends no sampling key: {k}");
    }
    // The other wire of the kind's section: the four kinds and a section
    // of the user's own build with the keys riding along.
    let entry = ProviderEntry {
        temperature: Some(0.2),
        max_tokens: Some(1024),
        top_k: Some(80),
        top_p: Some(0.95),
        min_p: Some(0.05),
        repeat_penalty: Some(1.05),
        repeat_last_n: Some(64),
        seed: Some(7),
        ..Default::default()
    };
    let body = CodexProvider::from_parts_with_source(
        "llama.cpp".to_string(),
        entry,
        &ConfigSource::default(),
    )
    .unwrap()
    .build_body(&one_user(), &[]);
    assert_eq!(body["max_tokens"], json!(1024));
    assert_eq!(body["seed"], json!(7));
}
