//! What the HTTP backends put on the wire and make of the answer, seen from
//! outside: a provider built from a config talks to a stub on a free port.

use std::sync::{Arc, Mutex};

use futures::StreamExt;
use serde_json::{json, Value};

use crate::ai::{Message, Provider, ProviderEvent, ToolCall, ToolSpec};
use crate::config::{Config, ConfigSource};

const SSE: &str = "text/event-stream";
const JSON: &str = "application/json";
const DONE: &str = "[DONE]";

/// One answer of the stub: status, content type, body.
type Reply = (u16, &'static str, String);

/// Path, header lines in lower case, and body of a request.
type Asked = (String, Vec<String>, Value);

/// Answers one request after the other and keeps what it was asked.
struct Stub {
    url: String,
    seen: Arc<Mutex<Vec<Asked>>>,
}

impl Stub {
    fn new(replies: Vec<Reply>) -> Self {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for (status, kind, body) in replies {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream);
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                let mut length = 0;
                let mut headers = Vec::new();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let line = line.trim().to_ascii_lowercase();
                    if line.is_empty() {
                        break;
                    }
                    if let Some(n) = line.strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap();
                    }
                    headers.push(line);
                }
                let mut raw = vec![0; length];
                reader.read_exact(&mut raw).unwrap();
                let path = first.split(' ').nth(1).unwrap_or("").to_string();
                let sent = serde_json::from_slice(&raw).unwrap_or(Value::Null);
                log.lock().unwrap().push((path, headers, sent));
                let _ = write!(
                    reader.get_mut(),
                    "HTTP/1.1 {status} X\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self { url, seen }
    }

    /// The body of request `at`.
    fn body(&self, at: usize) -> Value {
        self.seen.lock().unwrap()[at].2.clone()
    }

    /// The Authorization header of request `at`.
    fn authorization(&self, at: usize) -> Option<String> {
        let seen = self.seen.lock().unwrap();
        let mut lines = seen[at].1.iter();
        lines.find_map(|l| Some(l.strip_prefix("authorization:")?.trim().to_string()))
    }

    /// The `x-api-key` header of request `at`, which the Anthropic wire puts
    /// its key under.
    fn x_api_key(&self, at: usize) -> Option<String> {
        let seen = self.seen.lock().unwrap();
        let mut lines = seen[at].1.iter();
        lines.find_map(|l| Some(l.strip_prefix("x-api-key:")?.trim().to_string()))
    }

    fn paths(&self) -> Vec<String> {
        let seen = self.seen.lock().unwrap();
        seen.iter().map(|(path, _, _)| path.clone()).collect()
    }
}

fn sse(frames: &[Value]) -> Reply {
    let body = frames
        .iter()
        .map(|f| match f.as_str() {
            Some(raw) => format!("data: {raw}\n\n"),
            None => format!("data: {f}\n\n"),
        })
        .collect();
    (200, SSE, body)
}

/// The provider for `kind`; `extra` are more lines of its table.
fn provider(kind: &str, url: &str, extra: &str) -> Box<dyn Provider> {
    std::env::set_var("AGENT_CLI_WIRE_TEST_KEY", "k");
    let key = match kind {
        "claude" => "api_key_env = \"AGENT_CLI_WIRE_TEST_KEY\"\n",
        _ => "",
    };
    let mut cfg: Config = toml::from_str(&format!(
        "[provider]\nkind = \"{kind}\"\n[provider.\"{kind}\"]\nbase_url = \"{url}\"\n{key}{extra}\n"
    ))
    .unwrap();
    crate::ai::build(&mut cfg, &ConfigSource::default()).unwrap()
}

const CLOUD: &str = "api_key_env = \"AGENT_CLI_WIRE_TEST_KEY\"\n";
const CLOUD_ANTHROPIC: &str = "api_key_env = \"AGENT_CLI_WIRE_TEST_KEY\"\napi = \"anthropic\"\n";

async fn ask(p: &dyn Provider, messages: &[Message]) -> Vec<ProviderEvent> {
    let tools = [ToolSpec {
        name: "bash".into(),
        description: "run".into(),
        schema: json!({"type": "object"}),
    }];
    let stream = p.complete_stream(messages, &tools).await.unwrap();
    stream.collect().await
}

fn text(events: &[ProviderEvent]) -> String {
    let texts = events.iter().filter_map(|e| match e {
        ProviderEvent::Text { delta } => Some(delta.as_str()),
        _ => None,
    });
    texts.collect()
}

/// The notices that the answer was cut off.
fn cut_off(events: &[ProviderEvent]) -> Vec<&str> {
    let notices = events.iter().filter_map(|e| match e {
        ProviderEvent::CutOff { message } => Some(message.as_str()),
        _ => None,
    });
    notices.collect()
}

fn errors(events: &[ProviderEvent]) -> Vec<&str> {
    let errors = events.iter().filter_map(|e| match e {
        ProviderEvent::Error { message } => Some(message.as_str()),
        _ => None,
    });
    errors.collect()
}

fn calls(events: &[ProviderEvent]) -> Vec<(String, String, Value)> {
    let calls = events.iter().filter_map(|e| match e {
        ProviderEvent::ToolUse { id, name, args } => Some((id.clone(), name.clone(), args.clone())),
        _ => None,
    });
    calls.collect()
}

/// The ids of the calls whose arguments are not JSON.
fn unreadable(events: &[ProviderEvent]) -> Vec<&str> {
    let ids = events.iter().filter_map(|e| match e {
        ProviderEvent::UnreadableCall { id, .. } => Some(id.as_str()),
        _ => None,
    });
    ids.collect()
}

fn user(content: &str) -> Message {
    Message::User {
        content: content.into(),
    }
}

fn called(content: &str, ids: &[&str]) -> Message {
    Message::Assistant {
        content: content.into(),
        tool_calls: ids
            .iter()
            .map(|id| ToolCall {
                id: id.to_string(),
                name: "bash".into(),
                arguments: json!({"command": format!("echo {id}")}),
            })
            .collect(),
        reasoning_content: None,
    }
}

fn result(id: &str) -> Message {
    Message::ToolResult {
        tool_use_id: id.into(),
        content: format!("out {id}"),
        is_error: false,
    }
}

// ── The answer: tool calls of the Chat Completions wire ──────────────────

/// The delta of one tool call; `head` is its id and name.
fn piece(index: u64, head: Option<(&str, &str)>, arguments: &str) -> Value {
    let mut call = json!({"index": index, "function": {"arguments": arguments}});
    if let Some((id, name)) = head {
        call["id"] = json!(id);
        call["type"] = json!("function");
        call["function"]["name"] = json!(name);
    }
    json!({"choices": [{"delta": {"tool_calls": [call]}}]})
}

fn finish(reason: &str) -> Value {
    json!({"choices": [{"delta": {}, "finish_reason": reason}]})
}

fn two_calls() -> Vec<(String, String, Value)> {
    vec![
        ("t1".into(), "bash".into(), json!({"command": "echo 0"})),
        ("t2".into(), "read".into(), json!({"file_path": "a"})),
    ]
}

async fn both_calls_arrive(kind: &str, extra: &str) {
    let stub = Stub::new(vec![sse(&[
        piece(0, Some(("t1", "bash")), ""),
        piece(0, None, "{\"command\":"),
        piece(1, Some(("t2", "read")), "{\"file_path\""),
        // The pieces of two calls may alternate: the index tells them apart.
        piece(0, None, "\"echo 0\"}"),
        piece(1, None, ":\"a\"}"),
        finish("tool_calls"),
        json!(DONE),
    ])]);
    let events = ask(&*provider(kind, &stub.url, extra), &[user("go")]).await;
    assert_eq!(calls(&events), two_calls(), "{kind}");
}

#[tokio::test]
async fn every_call_of_an_answer_arrives_codex() {
    both_calls_arrive("codex", "").await;
}

#[tokio::test]
async fn every_call_of_an_answer_arrives_strata() {
    both_calls_arrive("strata", "").await;
}

#[tokio::test]
async fn every_call_of_an_answer_arrives_maya() {
    both_calls_arrive("maya", "").await;
}

#[tokio::test]
async fn every_call_of_an_answer_arrives_coralbricks() {
    both_calls_arrive("coralbricks", CLOUD).await;
}

#[tokio::test]
async fn every_call_of_an_answer_arrives_opencode() {
    both_calls_arrive("opencode", CLOUD).await;
}

#[tokio::test]
async fn every_call_of_an_answer_arrives_llamacpp() {
    both_calls_arrive("llama.cpp", "").await;
}

/// Servers that send no index, the same one for all, or no id.
#[tokio::test]
async fn calls_without_a_usable_index_are_told_apart_by_their_heads() {
    let whole = |id: Value, index: Value, arg: &str| json!({"id": id, "index": index, "function": {"name": "bash", "arguments": arg}});
    for index in [Value::Null, json!(0)] {
        let stub = Stub::new(vec![sse(&[
            json!({"choices": [{"delta": {"tool_calls": [
                whole(json!("a"), index.clone(), "{\"n\":1}"),
                whole(json!("b"), index.clone(), "{\"n\":2}"),
            ]}}]}),
            json!(DONE),
        ])]);
        let got = calls(&ask(&*provider("codex", &stub.url, ""), &[user("go")]).await);
        let ids: Vec<_> = got
            .iter()
            .map(|c| (c.0.as_str(), c.2["n"].clone()))
            .collect();
        assert_eq!(ids, [("a", json!(1)), ("b", json!(2))]);
    }
    let stub = Stub::new(vec![sse(&[
        json!({"choices": [{"delta": {"tool_calls": [
            whole(Value::Null, json!(0), "{}"),
            whole(Value::Null, json!(1), "{}"),
        ]}}]}),
        json!(DONE),
    ])]);
    let got = calls(&ask(&*provider("codex", &stub.url, ""), &[user("go")]).await);
    assert_eq!(got.len(), 2);
    assert!(!got[0].0.is_empty() && got[0].0 != got[1].0, "{got:?}");
}

const CHAT: [(&str, &str); 6] = [
    ("codex", ""),
    ("strata", ""),
    ("maya", ""),
    ("coralbricks", CLOUD),
    ("opencode", CLOUD),
    ("llama.cpp", ""),
];

fn says(text: &str) -> Value {
    json!({"choices": [{"delta": {"content": text}}]})
}

#[tokio::test]
async fn an_answer_that_ends_with_length_is_reported_and_its_half_call_is_not_run() {
    for (kind, extra) in CHAT {
        for half in ["{\"command\":\"rm", ""] {
            let stub = Stub::new(vec![sse(&[
                says("so far"),
                piece(0, Some(("t0", "bash")), ""),
                piece(1, Some(("t1", "bash")), "{\"command\":\"ls\"}"),
                piece(2, Some(("t2", "read")), half),
                finish("length"),
                finish("length"),
                json!(DONE),
            ])]);
            let events = ask(&*provider(kind, &stub.url, extra), &[user("go")]).await;
            assert_eq!(text(&events), "so far");
            let [shown] = cut_off(&events)[..] else {
                panic!("{kind}: {events:?}");
            };
            assert!(
                shown.starts_with(&format!("[provider.{kind}] length: "))
                    && shown.ends_with("; its tool call (read) is incomplete and was not run"),
                "{shown}"
            );
            let ids: Vec<_> = calls(&events).into_iter().map(|c| c.0).collect();
            assert_eq!(ids, ["t0", "t1"], "{kind}");
        }
    }
}

#[tokio::test]
async fn a_call_without_arguments_runs_when_the_answer_is_complete() {
    for (kind, extra) in CHAT {
        let stub = Stub::new(vec![sse(&[
            piece(0, Some(("t1", "bash")), ""),
            finish("tool_calls"),
            json!(DONE),
        ])]);
        let events = ask(&*provider(kind, &stub.url, extra), &[user("go")]).await;
        assert_eq!(
            calls(&events),
            [("t1".into(), "bash".into(), json!({}))],
            "{kind}"
        );
        assert!(cut_off(&events).is_empty());
    }
}

#[tokio::test]
async fn an_error_in_the_middle_of_a_stream_is_reported_and_no_call_runs() {
    let call = || piece(0, Some(("t1", "bash")), "{\"command\":\"ls\"}");
    for (kind, extra) in CHAT {
        for (error, shown) in [
            (json!({"message": "overloaded", "code": 503}), "overloaded"),
            (json!("overloaded"), "overloaded"),
            (json!({"code": 503}), "{\"code\":503}"),
        ] {
            for rest in [vec![], vec![finish("tool_calls"), json!(DONE)]] {
                let failure = json!({ "error": error });
                let frames = [vec![says("so far"), call(), failure], rest].concat();
                let stub = Stub::new(vec![sse(&frames)]);
                let events = ask(&*provider(kind, &stub.url, extra), &[user("go")]).await;
                assert_eq!(text(&events), "so far");
                assert_eq!(
                    errors(&events),
                    [format!("[provider.{kind}] error: {shown}")]
                );
                assert!(calls(&events).is_empty(), "{kind}: {events:?}");
            }
        }
        // Some services send the field with every event.
        for nothing in [Value::Null, json!(false), json!(""), json!({}), json!([])] {
            let mut fine = says("fine");
            fine["error"] = nothing;
            let stub = Stub::new(vec![sse(&[fine, finish("stop"), json!(DONE)])]);
            let events = ask(&*provider(kind, &stub.url, extra), &[user("go")]).await;
            assert_eq!((text(&events).as_str(), errors(&events).len()), ("fine", 0));
        }
    }
}

#[tokio::test]
async fn an_error_in_the_middle_of_a_stream_is_reported_ollama() {
    let call = json!({"function": {"name": "bash", "arguments": {"command": "ls"}}});
    let answer = json!({"message": {"content": "so far", "tool_calls": [call]}, "error": ""});
    let failure = json!({"error": "model runner has unexpectedly stopped"});
    let end = json!({"message": {"content": "more"}, "done": true});
    let body = format!("{answer}\n{failure}\n{end}\n");
    let stub = Stub::new(vec![(200, JSON, body)]);
    let events = ask(&*provider("ollama", &stub.url, ""), &[user("go")]).await;
    assert_eq!(text(&events), "so far");
    assert_eq!(
        errors(&events),
        ["[provider.ollama] error: model runner has unexpectedly stopped"]
    );
}

/// A summary of the history is used only then.
#[tokio::test]
async fn only_a_complete_answer_ends_with_done() {
    let done = |events: &[ProviderEvent]| matches!(events.last(), Some(ProviderEvent::Done));
    for (kind, extra) in CHAT {
        for (frames, complete) in [
            (vec![says("a")], false),
            (vec![says("a"), finish("stop")], true),
            (vec![says("a"), json!(DONE)], true),
        ] {
            let stub = Stub::new(vec![sse(&frames)]);
            let events = ask(&*provider(kind, &stub.url, extra), &[user("go")]).await;
            assert_eq!(done(&events), complete, "{kind}: {events:?}");
        }
    }
    for (kind, extra) in ANTHROPIC {
        let whole = message(&[text_block("a")], "end_turn");
        let mut half = whole.clone();
        half.2.truncate(half.2.find("message_delta").unwrap() - 30);
        for (reply, complete) in [(whole, true), (half, false)] {
            let stub = Stub::new(vec![reply]);
            let events = ask(&*provider(kind, &stub.url, extra), &[user("go")]).await;
            assert_eq!(done(&events), complete, "{kind}: {events:?}");
        }
    }
    for complete in [true, false] {
        let line = json!({"message": {"content": "a"}, "done": complete});
        let stub = Stub::new(vec![(200, JSON, format!("{line}\n"))]);
        let events = ask(&*provider("ollama", &stub.url, ""), &[user("go")]).await;
        assert_eq!(done(&events), complete, "{events:?}");
    }
}

/// The service would refuse the whole request because of it.
#[tokio::test]
async fn arguments_that_are_no_object_go_back_as_an_empty_one() {
    for (kind, extra) in CHAT {
        for arguments in [json!(["ls"]), json!("ls"), json!(1)] {
            let mut calls = called("", &["t1"]);
            if let Message::Assistant { tool_calls, .. } = &mut calls {
                tool_calls[0].arguments = arguments;
            }
            let stub = Stub::new(vec![sse(&[says("a"), json!(DONE)])]);
            let messages = [user("go"), calls, result("t1")];
            ask(&*provider(kind, &stub.url, extra), &messages).await;
            let sent = &stub.body(0)["messages"][1]["tool_calls"][0]["function"];
            assert_eq!(sent["arguments"], "{}", "{kind}");
        }
    }
}

#[tokio::test]
async fn a_call_with_unreadable_arguments_does_not_arrive_as_one_to_run() {
    for (kind, extra) in CHAT {
        for reason in ["tool_calls", "stop"] {
            let stub = Stub::new(vec![sse(&[
                piece(0, Some(("t1", "bash")), "{\"command\":\"rm"),
                piece(1, Some(("t2", "bash")), "{\"command\":\"ls\"}"),
                finish(reason),
                json!(DONE),
            ])]);
            let events = ask(&*provider(kind, &stub.url, extra), &[user("go")]).await;
            let ids: Vec<_> = calls(&events).into_iter().map(|c| c.0).collect();
            assert_eq!(ids, ["t2"], "{kind}");
            assert_eq!(unreadable(&events), ["t1"], "{kind}");
        }
    }
    for (kind, extra) in ANTHROPIC {
        let blocks = [
            tool_block("t1", "{\"command\":\"rm"),
            tool_block("t2", "{\"command\":\"ls\"}"),
            tool_block("t3", "{\"command\":"),
        ];
        let stub = Stub::new(vec![message(&blocks, "tool_use")]);
        let events = ask(&*provider(kind, &stub.url, extra), &[user("go")]).await;
        let ids: Vec<_> = calls(&events).into_iter().map(|c| c.0).collect();
        assert_eq!(ids, ["t2"], "{kind}");
        assert_eq!(unreadable(&events), ["t1", "t3"], "{kind}");
    }
}

/// A body that ends without `[DONE]`: only a finish reason shows that the calls
/// are complete.
#[tokio::test]
async fn calls_of_a_stream_that_ends_early_are_reported_and_not_run() {
    let call = || piece(0, Some(("t1", "bash")), "{\"command\":\"ls\"}");
    for (kind, extra) in CHAT {
        let stub = Stub::new(vec![
            sse(&[says("so far"), call()]),
            sse(&[call(), finish("stop")]),
            sse(&[says("so far")]),
        ]);
        let p = provider(kind, &stub.url, extra);
        let events = ask(&*p, &[user("go")]).await;
        assert_eq!(text(&events), "so far");
        assert!(calls(&events).is_empty(), "{kind}: {events:?}");
        assert_eq!(
            errors(&events),
            [format!(
                "[provider.{kind}] the stream ended before the answer was complete; \
                 not run: bash"
            )]
        );

        let events = ask(&*p, &[user("go")]).await;
        assert_eq!(calls(&events).len(), 1, "{kind}: {events:?}");
        assert!(errors(&events).is_empty());

        let events = ask(&*p, &[user("go")]).await;
        assert!(errors(&events).is_empty(), "{kind}: {events:?}");
    }
}

#[tokio::test]
async fn an_answer_that_ends_with_length_is_reported_ollama() {
    for (reason, notices) in [("length", 1), ("stop", 0)] {
        let answer = json!({"message": {"content": "so far"}, "done": false});
        let end = json!({"message": {"content": ""}, "done": true, "done_reason": reason});
        let stub = Stub::new(vec![(200, JSON, format!("{answer}\n{end}\n"))]);
        let events = ask(&*provider("ollama", &stub.url, ""), &[user("go")]).await;
        assert_eq!(text(&events), "so far");
        assert_eq!(cut_off(&events).len(), notices, "{events:?}");
    }
}

/// The last line or frame counts without the line break behind it.
#[tokio::test]
async fn an_answer_whose_last_line_is_not_ended_is_read_to_its_end() {
    let answer = json!({"message": {"content": "so "}, "done": false});
    let end = json!({"message": {"content": "far"}, "done": true, "done_reason": "length"});
    let stub = Stub::new(vec![(200, JSON, format!("{answer}\n{end}"))]);
    let events = ask(&*provider("ollama", &stub.url, ""), &[user("go")]).await;
    assert_eq!(text(&events), "so far");
    assert_eq!(cut_off(&events).len(), 1);

    for (kind, extra) in CHAT {
        for line_break in ["", "\n"] {
            let body = format!("data: {}\n\ndata: {}{line_break}", says("so "), says("far"));
            let stub = Stub::new(vec![(200, SSE, body)]);
            let events = ask(&*provider(kind, &stub.url, extra), &[user("go")]).await;
            assert_eq!(text(&events), "so far", "{kind}");
        }
    }
}

#[tokio::test]
async fn a_refused_or_withheld_answer_is_an_error_and_its_calls_do_not_arrive() {
    let refusal = |text: &str| json!({"choices": [{"delta": {"refusal": text}}]});
    let call = || piece(0, Some(("t1", "bash")), "{\"command\":\"rm");
    for (kind, extra) in CHAT {
        for (frames, expected) in [
            (
                vec![says("so"), call(), finish("content_filter")],
                "content_filter: the service withheld the answer or the rest of it",
            ),
            (
                vec![refusal("I can't "), refusal("do that."), finish("stop")],
                "refusal: I can't do that.",
            ),
        ] {
            let mut frames = frames;
            // Some servers repeat the reason with the usage.
            frames.extend([frames[frames.len() - 1].clone(), json!(DONE)]);
            let stub = Stub::new(vec![sse(&frames)]);
            let events = ask(&*provider(kind, &stub.url, extra), &[user("go")]).await;
            assert_eq!(errors(&events), [format!("[provider.{kind}] {expected}")]);
            assert!(calls(&events).is_empty(), "{events:?}");
        }
    }
}

// ── The request: calls and results of earlier answers ────────────────────

/// A turn with two calls, and halves whose other one is gone: the result at the
/// start, the call `lost`, and an answer that consisted of such a call.
fn history() -> Vec<Message> {
    vec![
        result("gone"),
        user("one"),
        called("both", &["t1", "lost", "t2"]),
        result("t2"),
        result("t1"),
        called("", &["never"]),
        user("two"),
        called("", &["t3"]),
        result("t3"),
    ]
}

/// The messages `kind` sends for `history`.
async fn sent_messages(kind: &str, extra: &str) -> Value {
    let stub = Stub::new(vec![(200, SSE, String::new())]);
    ask(&*provider(kind, &stub.url, extra), &history()).await;
    stub.body(0)["messages"].clone()
}

async fn chat_completions_pairs_calls_and_results(kind: &str, extra: &str) {
    let call = |id: &str| {
        json!({"id": id, "type": "function", "function": {
            "name": "bash", "arguments": format!("{{\"command\":\"echo {id}\"}}")
        }})
    };
    let tool =
        |id: &str| json!({"role": "tool", "tool_call_id": id, "content": format!("out {id}")});
    assert_eq!(
        sent_messages(kind, extra).await,
        json!([
            {"role": "user", "content": "one"},
            {"role": "assistant", "content": "both", "tool_calls": [call("t1"), call("t2")]},
            tool("t1"),
            tool("t2"),
            {"role": "user", "content": "two"},
            {"role": "assistant", "content": null, "tool_calls": [call("t3")]},
            tool("t3"),
        ]),
        "{kind}"
    );
}

#[tokio::test]
async fn calls_and_results_are_sent_in_pairs_codex() {
    chat_completions_pairs_calls_and_results("codex", "").await;
}

#[tokio::test]
async fn calls_and_results_are_sent_in_pairs_strata() {
    chat_completions_pairs_calls_and_results("strata", "").await;
}

#[tokio::test]
async fn calls_and_results_are_sent_in_pairs_maya() {
    chat_completions_pairs_calls_and_results("maya", "").await;
}

#[tokio::test]
async fn calls_and_results_are_sent_in_pairs_coralbricks() {
    chat_completions_pairs_calls_and_results("coralbricks", CLOUD).await;
}

/// The key goes out only where one is configured, and a refusal is reported
/// under the name of the kind.
#[tokio::test]
async fn maya_and_coralbricks_send_their_model_and_only_their_own_key() {
    let bearer = Some("bearer k".to_string());
    for (kind, extra, model, key) in [
        ("maya", "", "maya", None),
        ("maya", CLOUD, "maya", bearer.clone()),
        ("coralbricks", CLOUD, "coralbricks/glm-5.4-value", bearer),
    ] {
        let refusal = json!({"error": {"code": "missing_api_key"}}).to_string();
        let stub = Stub::new(vec![(401, JSON, refusal)]);
        let p = provider(kind, &format!("{}/v1", stub.url), extra);
        assert_eq!((p.name(), p.model()), (kind, model));
        let err = match p.complete_stream(&[user("go")], &[]).await {
            Ok(_) => panic!("{kind}: a refusal is an error"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains(kind) && err.contains("HTTP 401"), "{err}");
        assert_eq!(stub.paths(), ["/v1/chat/completions"]);
        assert_eq!(stub.body(0)["model"], model);
        assert_eq!(stub.authorization(0), key, "{kind}");
    }
}

#[tokio::test]
async fn calls_and_results_are_sent_in_pairs_llamacpp() {
    chat_completions_pairs_calls_and_results("llama.cpp", "").await;
}

#[tokio::test]
async fn calls_and_results_are_sent_in_pairs_opencode() {
    chat_completions_pairs_calls_and_results("opencode", CLOUD).await;
}

async fn anthropic_pairs_calls_and_results(kind: &str, extra: &str) {
    let call = |id: &str| {
        json!({"type": "tool_use", "id": id, "name": "bash",
               "input": {"command": format!("echo {id}")}})
    };
    let result = |id: &str| {
        json!({"type": "tool_result", "tool_use_id": id, "is_error": false,
               "content": format!("out {id}")})
    };
    assert_eq!(
        sent_messages(kind, extra).await,
        json!([
            {"role": "user", "content": "one"},
            {"role": "assistant", "content": [
                {"type": "text", "text": "both"}, call("t1"), call("t2")
            ]},
            {"role": "user", "content": [result("t1"), result("t2")]},
            {"role": "user", "content": "two"},
            {"role": "assistant", "content": [call("t3")]},
            {"role": "user", "content": [result("t3")]},
        ]),
        "{kind}"
    );
}

#[tokio::test]
async fn calls_and_results_are_sent_in_pairs_claude() {
    anthropic_pairs_calls_and_results("claude", "").await;
}

#[tokio::test]
async fn calls_and_results_are_sent_in_pairs_opencode_anthropic() {
    anthropic_pairs_calls_and_results("opencode", CLOUD_ANTHROPIC).await;
}

#[tokio::test]
async fn calls_and_results_are_sent_in_pairs_ollama() {
    let call = |id: &str| {
        json!({"id": id, "function": {
            "name": "bash", "arguments": {"command": format!("echo {id}")}
        }})
    };
    let tool = |id: &str| {
        json!({"role": "tool", "tool_call_id": id, "tool_name": "bash",
               "content": format!("out {id}")})
    };
    assert_eq!(
        sent_messages("ollama", "").await,
        json!([
            {"role": "user", "content": "one"},
            {"role": "assistant", "content": "both", "tool_calls": [call("t1"), call("t2")]},
            tool("t1"),
            tool("t2"),
            {"role": "user", "content": "two"},
            {"role": "assistant", "content": "", "tool_calls": [call("t3")]},
            tool("t3"),
        ])
    );
}

/// Ollama servers may give no ids; the calls are then told apart by their order.
#[tokio::test]
async fn calls_without_ids_keep_their_results() {
    let answer = json!({"message": {"content": "", "tool_calls": [
        {"function": {"name": "bash", "arguments": {"n": 1}}},
        {"function": {"name": "read", "arguments": {"n": 2}}},
    ]}, "done": true});
    let stub = Stub::new(vec![
        (200, JSON, format!("{answer}\n")),
        (200, JSON, String::new()),
    ]);
    let p = provider("ollama", &stub.url, "");
    let got = calls(&ask(&*p, &[user("go")]).await);
    assert_eq!(got.len(), 2);
    let out = |id: &str, content: &str| Message::ToolResult {
        tool_use_id: id.into(),
        content: content.into(),
        is_error: false,
    };
    let made = got.iter().map(|(id, name, args)| ToolCall {
        id: id.clone(),
        name: name.clone(),
        arguments: args.clone(),
    });
    let history = [
        user("go"),
        Message::Assistant {
            content: String::new(),
            tool_calls: made.collect(),
            reasoning_content: None,
        },
        out(&got[0].0, "first"),
        out(&got[1].0, "second"),
    ];
    ask(&*p, &history).await;
    let sent = stub.body(1)["messages"].clone();
    assert_eq!(sent[1]["tool_calls"].as_array().unwrap().len(), 2);
    let results = [&sent[2], &sent[3]].map(|m| (m["tool_name"].clone(), m["content"].clone()));
    assert_eq!(
        results,
        [
            (json!("bash"), json!("first")),
            (json!("read"), json!("second"))
        ]
    );
}

// ── The Anthropic wire: output limit ─────────────────────────────────────

fn block(start: Value, deltas: &[Value]) -> Vec<Value> {
    let mut frames =
        vec![json!({"type": "content_block_start", "index": 0, "content_block": start})];
    let delta = |d| json!({"type": "content_block_delta", "index": 0, "delta": d});
    frames.extend(deltas.iter().map(delta));
    frames.push(json!({"type": "content_block_stop", "index": 0}));
    frames
}

fn text_block(text: &str) -> Vec<Value> {
    block(
        json!({"type": "text", "text": ""}),
        &[json!({"type": "text_delta", "text": text})],
    )
}

/// `input` is the JSON text as streamed, perhaps cut short.
fn tool_block(id: &str, input: &str) -> Vec<Value> {
    block(
        json!({"type": "tool_use", "id": id, "name": "bash", "input": {}}),
        &[json!({"type": "input_json_delta", "partial_json": input})],
    )
}

fn message(blocks: &[Vec<Value>], stop_reason: &str) -> Reply {
    let mut frames = blocks.concat();
    frames.push(json!({"type": "message_delta", "delta": {"stop_reason": stop_reason}}));
    frames.push(json!({"type": "message_stop"}));
    sse(&frames)
}

const ANTHROPIC: [(&str, &str); 2] = [("claude", ""), ("opencode", CLOUD_ANTHROPIC)];

#[tokio::test]
async fn the_output_limit_is_the_configured_one_and_has_a_usable_default() {
    for (kind, extra) in ANTHROPIC {
        for (line, limit) in [
            ("", 32_000),
            ("max_tokens = 5000", 5000),
            ("model = \"claude-3-haiku-20240307\"", 4096),
        ] {
            let stub = Stub::new(vec![message(&[text_block("hi")], "end_turn")]);
            let p = provider(kind, &stub.url, &format!("{extra}{line}"));
            let events = ask(&*p, &[user("go")]).await;
            assert_eq!(stub.body(0)["max_tokens"], json!(limit), "{kind} {line}");
            assert_eq!(text(&events), "hi");
            assert!(cut_off(&events).is_empty(), "{events:?}");
        }
    }
}

#[tokio::test]
async fn an_answer_cut_off_at_the_limit_is_reported_and_its_half_call_is_not_run() {
    for (kind, extra) in ANTHROPIC {
        for half in ["{\"command\":\"rm", ""] {
            let stub = Stub::new(vec![message(
                &[
                    text_block("so far"),
                    tool_block("t1", "{\"command\":\"ls\"}"),
                    tool_block("t2", half),
                ],
                "max_tokens",
            )]);
            let p = provider(kind, &stub.url, &format!("{extra}max_tokens = 5000"));
            let events = ask(&*p, &[user("go")]).await;
            assert_eq!(text(&events), "so far", "the notice is no part of it");
            let [shown] = cut_off(&events)[..] else {
                panic!("{events:?}");
            };
            assert!(
                shown.contains(&format!("[provider.{kind}] max_tokens"))
                    && shown.contains("cut off at 5000")
                    && shown.contains("(bash) is incomplete"),
                "{shown}"
            );
            let ids: Vec<_> = calls(&events).into_iter().map(|c| c.0).collect();
            assert_eq!(ids, ["t1"]);
        }
    }
}

/// The agent runs no call of an answer with an error, the complete ones
/// included.
#[tokio::test]
async fn a_refused_answer_is_an_error_and_its_half_call_does_not_arrive() {
    let details = json!({"type": "refusal", "category": "cyber", "explanation": "Not this."});
    let unnamed = json!({"type": "refusal", "category": null, "explanation": null});
    for (kind, extra) in ANTHROPIC {
        for (details, more) in [
            (&details, " (cyber): Not this."),
            (&unnamed, ""),
            (&Value::Null, ""),
        ] {
            for blocks in [
                vec![],
                vec![text_block("so far"), tool_block("t1", "{\"command\":\"rm")],
            ] {
                let mut frames = blocks.concat();
                frames.push(json!({"type": "message_delta", "delta": {
                    "stop_reason": "refusal", "stop_details": details
                }}));
                frames.push(json!({"type": "message_stop"}));
                let stub = Stub::new(vec![sse(&frames)]);
                let events = ask(&*provider(kind, &stub.url, extra), &[user("go")]).await;
                let expected = format!("[provider.{kind}] refusal: the request was declined{more}");
                assert_eq!(errors(&events), [expected]);
                assert!(calls(&events).is_empty(), "{events:?}");
            }
        }
    }
}

/// The body ends without `message_stop`: only a stop reason shows that the
/// answer is complete.
#[tokio::test]
async fn calls_of_a_stream_that_ends_early_are_reported_and_not_run_claude() {
    let whole = || tool_block("t1", "{\"command\":\"ls\"}");
    let half = || tool_block("t2", "{\"command\":\"rm");
    let stop = json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}});
    for (kind, extra) in ANTHROPIC {
        for (blocks, names) in [
            (vec![text_block("so far"), whole()], "bash"),
            (vec![whole(), half()], "bash, bash"),
            (vec![half()], "bash"),
        ] {
            let stub = Stub::new(vec![sse(&blocks.concat())]);
            let events = ask(&*provider(kind, &stub.url, extra), &[user("go")]).await;
            assert_eq!(
                errors(&events),
                [format!(
                    "[provider.{kind}] the stream ended before the answer was complete; \
                     not run: {names}"
                )]
            );
        }
        let failure = json!({"type": "error", "error": {"message": "overloaded"}});
        let stub = Stub::new(vec![sse(&[whole(), half(), vec![failure]].concat())]);
        let events = ask(&*provider(kind, &stub.url, extra), &[user("go")]).await;
        assert_eq!(errors(&events), ["overloaded"]);

        let complete = [whole(), vec![stop.clone()]].concat();
        let stub = Stub::new(vec![sse(&complete), sse(&text_block("so far"))]);
        let p = provider(kind, &stub.url, extra);
        let events = ask(&*p, &[user("go")]).await;
        assert_eq!((calls(&events).len(), errors(&events).len()), (1, 0));
        let events = ask(&*p, &[user("go")]).await;
        assert_eq!(
            (text(&events).as_str(), errors(&events).len()),
            ("so far", 0)
        );
    }
}

#[tokio::test]
async fn every_call_of_an_answer_arrives_claude() {
    for (kind, extra) in ANTHROPIC {
        let stub = Stub::new(vec![message(
            &[
                // A tool without parameters may be called with no input at all.
                tool_block("t0", ""),
                tool_block("t1", "{\"n\":1}"),
                tool_block("t2", "{\"n\":2}"),
                tool_block("t3", ""),
            ],
            "tool_use",
        )]);
        let got = calls(&ask(&*provider(kind, &stub.url, extra), &[user("go")]).await);
        let ids: Vec<_> = got.iter().map(|c| c.0.as_str()).collect();
        assert_eq!(ids, ["t0", "t1", "t2", "t3"]);
        assert_eq!((&got[0].2, &got[2].2), (&json!({}), &json!({"n": 2})));
    }
}

// ── The Anthropic wire: thinking ─────────────────────────────────────────

/// What `[provider.claude]` with `lines` sends as thinking and temperature.
async fn thinking_sent(lines: &str) -> (Value, Value) {
    let stub = Stub::new(vec![message(&[text_block("hi")], "end_turn")]);
    ask(&*provider("claude", &stub.url, lines), &[user("go")]).await;
    let body = stub.body(0);
    if let Some(budget) = body["thinking"]["budget_tokens"].as_u64() {
        assert!(budget >= 1024 && budget < body["max_tokens"].as_u64().unwrap());
    }
    (body["thinking"].clone(), body["temperature"].clone())
}

#[tokio::test]
async fn thinking_is_asked_for_in_the_form_the_model_takes() {
    let adaptive = json!({"type": "adaptive", "display": "summarized"});
    let budget = json!({"type": "enabled", "budget_tokens": 1024});
    for (lines, thinking) in [
        // The defaults, and the model of the samples.
        ("", &adaptive),
        ("model = \"claude-opus-5-5\"", &adaptive),
        ("model = \"claude-sonnet-4-6\"", &adaptive),
        ("model = \"claude-mythos-preview\"", &adaptive),
        ("model = \"claude-haiku-4-5-20251001\"", &budget),
        ("model = \"claude-opus-4-5\"", &budget),
        ("model = \"other-maker-1\"", &budget),
        // Neither can think: a model before 3.7, and a limit without room.
        ("model = \"claude-3-haiku-20240307\"", &Value::Null),
        (
            "model = \"claude-haiku-4-5\"\nmax_tokens = 1024",
            &Value::Null,
        ),
        ("thinking = false", &Value::Null),
    ] {
        assert_eq!(&thinking_sent(lines).await.0, thinking, "{lines}");
    }
}

/// The other models that think by default refuse every way to switch it off,
/// and those before Claude 5 do not think unasked.
#[tokio::test]
async fn thinking_is_switched_off_in_the_form_the_model_takes() {
    let disabled = json!({"type": "disabled"});
    let between_tools = json!({"type": "between_tools"});
    for (model, thinking) in [
        ("claude-opus-5", &disabled),
        ("claude-sonnet-5", &disabled),
        ("claude-haiku-5-5", &disabled),
        ("claude-sonnet-5-5", &between_tools),
        ("claude-opus-5-5", &Value::Null),
        ("claude-opus-5-6", &Value::Null),
        ("claude-sonnet-5-6", &Value::Null),
        ("claude-fable-5", &Value::Null),
        ("claude-fable-5-2", &Value::Null),
        ("claude-mythos-5", &Value::Null),
        ("claude-mythos-preview", &Value::Null),
        ("claude-opus-4-8", &Value::Null),
        ("claude-haiku-4-5", &Value::Null),
        ("other-maker-1", &Value::Null),
    ] {
        let lines = format!("thinking = false\ntemperature = 0.5\nmodel = \"{model}\"");
        let (sent, temperature) = thinking_sent(&lines).await;
        assert_eq!(&sent, thinking, "{model}");
        // No model from Claude 4.7 on takes one, thinking or not.
        let takes_one = ["claude-haiku-4-5", "other-maker-1"].contains(&model);
        assert_eq!(!temperature.is_null(), takes_one, "{model}");
    }
}

#[tokio::test]
async fn a_temperature_is_sent_only_where_the_model_takes_one() {
    for (lines, sent) in [
        ("", false),
        ("thinking = false", false),
        ("model = \"claude-haiku-4-5\"", false),
        ("model = \"claude-haiku-4-5\"\nthinking = false", true),
        ("model = \"claude-sonnet-4-6\"\nthinking = false", true),
        ("model = \"other-maker-1\"", true),
    ] {
        let (_, temperature) = thinking_sent(&format!("temperature = 0.5\n{lines}")).await;
        let expected = if sent { json!(0.5) } else { Value::Null };
        assert_eq!(temperature, expected, "{lines}");
    }
}

#[tokio::test]
async fn opencode_sends_a_temperature_only_where_the_model_takes_one() {
    for (lines, sent) in [
        ("api = \"anthropic\"\nmodel = \"claude-opus-4-7\"", false),
        ("api = \"anthropic\"\nmodel = \"claude-sonnet-5\"", false),
        ("api = \"anthropic\"\nmodel = \"claude-sonnet-4-6\"", true),
        ("api = \"anthropic\"\nmodel = \"minimax-m3.1-flash\"", true),
        ("model = \"claude-opus-4-7\"", true),
    ] {
        let stub = Stub::new(vec![(200, SSE, String::new())]);
        let lines = format!("{CLOUD}temperature = 0.5\n{lines}");
        ask(&*provider("opencode", &stub.url, &lines), &[user("go")]).await;
        let expected = if sent { json!(0.5) } else { Value::Null };
        assert_eq!(stub.body(0)["temperature"], expected, "{lines}");
    }
}

fn thinking_block(text: &str, signature: &str) -> Vec<Value> {
    block(
        json!({"type": "thinking", "thinking": "", "signature": ""}),
        &[
            json!({"type": "thinking_delta", "thinking": text}),
            json!({"type": "signature_delta", "signature": signature}),
        ],
    )
}

/// Two requests of a tool loop have been answered; the third is what counts.
fn loop_replies() -> Vec<Reply> {
    vec![
        message(
            &[
                thinking_block("", "sig1"),
                block(json!({"type": "redacted_thinking", "data": "xx"}), &[]),
                text_block("looking"),
                tool_block("t1", "{\"command\":\"echo t1\"}"),
            ],
            "tool_use",
        ),
        message(
            &[
                thinking_block("so", "sig2"),
                tool_block("t2", "{\"command\":\"echo t2\"}"),
            ],
            "tool_use",
        ),
        message(&[text_block("done")], "end_turn"),
    ]
}

fn thinking_in(messages: &Value) -> usize {
    let blocks = messages.as_array().unwrap().iter();
    blocks
        .filter_map(|m| m["content"].as_array())
        .flatten()
        .filter(|b| b["type"].as_str().unwrap().ends_with("thinking"))
        .count()
}

#[tokio::test]
async fn thinking_goes_back_unchanged_while_the_tool_loop_runs() {
    for (kind, extra) in ANTHROPIC {
        let mut replies = loop_replies();
        replies.push(message(&[text_block("hi")], "end_turn"));
        let stub = Stub::new(replies);
        let p = provider(kind, &stub.url, extra);
        let mut history = vec![user("go")];
        let events = ask(&*p, &history).await;
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, ProviderEvent::Thinking { .. })),
            "an empty thinking block shows nothing"
        );
        history.extend([called("looking", &["t1"]), result("t1")]);
        ask(&*p, &history).await;
        history.extend([called("", &["t2"]), result("t2")]);
        ask(&*p, &history).await;
        let sent = stub.body(2)["messages"].clone();
        assert_eq!(
            sent[1]["content"],
            json!([
                {"type": "thinking", "thinking": "", "signature": "sig1"},
                {"type": "redacted_thinking", "data": "xx"},
                {"type": "text", "text": "looking"},
                {"type": "tool_use", "id": "t1", "name": "bash", "input": {"command": "echo t1"}},
            ]),
            "{kind}"
        );
        assert_eq!(
            sent[3]["content"][0],
            json!({"type": "thinking", "thinking": "so", "signature": "sig2"})
        );

        // The turn is over: its thinking stays out, its calls do not.
        history.extend([called("done", &[]), user("next")]);
        p.begin_turn();
        ask(&*p, &history).await;
        let sent = stub.body(3)["messages"].clone();
        assert_eq!(thinking_in(&sent), 0);
        assert_eq!(sent[1]["content"][1]["id"], "t1");
    }
}

#[tokio::test]
async fn a_message_behind_the_results_does_not_end_the_tool_loop() {
    for (kind, extra) in ANTHROPIC {
        let mut replies = loop_replies();
        replies.push(message(&[text_block("hi")], "end_turn"));
        let stub = Stub::new(replies);
        let p = provider(kind, &stub.url, extra);
        p.begin_turn();
        let mut history = vec![user("go")];
        ask(&*p, &history).await;
        history.extend([called("looking", &["t1"]), result("t1"), user("report")]);
        ask(&*p, &history).await;
        let sent = stub.body(1)["messages"].clone();
        assert_eq!(thinking_in(&sent), 2, "{kind}");
        // The results come first; the text may follow them.
        assert_eq!(sent[2]["content"][0]["type"], "tool_result");
        assert_eq!(sent[3], json!({"role": "user", "content": "report"}));
        history.extend([called("", &["t2"]), result("t2"), user("another")]);
        ask(&*p, &history).await;
        assert_eq!(thinking_in(&stub.body(2)["messages"]), 3, "{kind}");

        // The same messages after a turn that was cancelled in its calls.
        p.begin_turn();
        ask(&*p, &history).await;
        assert_eq!(thinking_in(&stub.body(3)["messages"]), 0, "{kind}");
    }
}

/// A block is refused once something before it has changed.
#[tokio::test]
async fn thinking_is_left_out_when_the_conversation_before_it_has_changed() {
    let stub = Stub::new(loop_replies());
    let p = provider("claude", &stub.url, "");
    let mut history = vec![user("go")];
    ask(&*p, &history).await;
    history.extend([called("looking", &["t1"]), result("t1")]);
    ask(&*p, &history).await;
    assert_eq!(thinking_in(&stub.body(1)["messages"]), 2);
    history.extend([called("", &["t2"]), result("t2")]);
    if let Message::ToolResult { content, .. } = &mut history[2] {
        *content = "shortened".into();
    }
    ask(&*p, &history).await;
    assert_eq!(thinking_in(&stub.body(2)["messages"]), 0);
}

/// Compaction may leave an answer with its calls as the oldest message.
#[tokio::test]
async fn a_conversation_begins_with_the_user_and_keeps_its_thinking() {
    for (kind, extra) in ANTHROPIC {
        let stub = Stub::new(loop_replies());
        let p = provider(kind, &stub.url, extra);
        let summary = Message::System {
            content: "[Summary of 2 earlier message(s)]".into(),
        };
        let mut history = vec![summary, called("old", &["t0"]), result("t0"), user("go")];
        ask(&*p, &history).await;
        history.extend([called("looking", &["t1"]), result("t1")]);
        ask(&*p, &history).await;
        let sent = stub.body(1)["messages"].clone();
        let roles: Vec<_> = sent
            .as_array()
            .unwrap()
            .iter()
            .map(|m| &m["role"])
            .collect();
        let expected = ["user", "assistant", "user", "user", "assistant", "user"];
        assert_eq!(roles, expected, "{kind}");
        assert_eq!(sent[1]["content"][1]["id"], "t0");
        assert_eq!(sent[2]["content"][0]["tool_use_id"], "t0");
        assert_eq!(sent[4]["content"][0]["signature"], "sig1");
    }
}

// ── opencode: the session kept on a local server ─────────────────────────

fn session(id: &str) -> Reply {
    (200, JSON, json!({"id": id}).to_string())
}

fn said(text: &str) -> Reply {
    let body = json!({"info": {}, "parts": [{"type": "text", "text": text}]});
    (200, JSON, body.to_string())
}

fn system(content: &str) -> Message {
    Message::System {
        content: content.into(),
    }
}

#[tokio::test]
async fn a_cleared_conversation_does_not_go_on_in_the_old_session() {
    let stub = Stub::new(vec![session("s1"), said("1"), session("s2"), said("2")]);
    let p = provider("opencode", &stub.url, "persistent_session = true");
    ask(&*p, &[system("sys"), user("one")]).await;
    p.reset_conversation().await;
    // As long as before, so the length alone does not show it.
    ask(&*p, &[system("sys"), user("two")]).await;
    let paths = [
        "/session",
        "/session/s1/message",
        "/session",
        "/session/s2/message",
    ];
    assert_eq!(stub.paths(), paths);
    assert_eq!(stub.body(3)["system"], "sys");
}

#[tokio::test]
async fn a_lost_session_is_replaced_by_one_that_knows_the_conversation() {
    let stub = Stub::new(vec![
        session("s1"),
        said("first answer"),
        (404, JSON, "{}".into()),
        session("s2"),
        said("2"),
        said("3"),
    ]);
    let p = provider("opencode", &stub.url, "persistent_session = true");
    let mut history = vec![system("sys"), user("one")];
    ask(&*p, &history).await;
    history.extend([called("first answer", &[]), user("two")]);
    assert_eq!(text(&ask(&*p, &history).await), "2");
    assert_eq!(stub.body(2)["parts"][0]["text"], "User: two");
    assert_eq!(stub.paths()[4], "/session/s2/message");
    let sent = stub.body(4);
    assert_eq!(sent["system"], "sys");
    assert_eq!(
        sent["parts"][0]["text"],
        "User: one\n\nAssistant: first answer\n\nUser: two"
    );
    // From here on the new session knows it.
    history.extend([called("2", &[]), user("three")]);
    ask(&*p, &history).await;
    assert_eq!(stub.body(5)["parts"][0]["text"], "User: three");
}

// ── the provider of a section the program does not know ──────────────────

/// The provider a configured section under `section_name` describes, built
/// through `apply_overrides` (`--provider`) and `ai::build`, the way a run of
/// the program selects it. `extra` is the whole section except the address.
fn configured(section_name: &str, url: &str, extra: &str) -> Box<dyn Provider> {
    std::env::set_var("AGENT_CLI_WIRE_TEST_KEY", "k");
    let body = format!(
        "[provider]\nkind = \"claude\"\n[provider.{section_name}]\nbase_url = \"{url}\"\n{extra}\n"
    );
    let mut cfg: Config = toml::from_str(&body).unwrap();
    cfg.apply_overrides(Some(section_name), None);
    crate::ai::build(&mut cfg, &ConfigSource::default()).unwrap()
}

/// [`configured`] with `AGENT_CLI_WIRE_TEST_KEY` left out of the section.
fn configured_keyless(section_name: &str, url: &str, extra: &str) -> Box<dyn Provider> {
    let body = format!(
        "[provider]\nkind = \"claude\"\n[provider.{section_name}]\nbase_url = \"{url}\"\n{extra}\n"
    );
    let mut cfg: Config = toml::from_str(&body).unwrap();
    cfg.apply_overrides(Some(section_name), None);
    crate::ai::build(&mut cfg, &ConfigSource::default()).unwrap()
}

#[tokio::test]
async fn a_configured_name_builds_a_provider_under_it_on_both_wires() {
    // A variable of this test's own: other tests of the file set and remove
    // theirs while this one runs.
    std::env::set_var("AGENT_CLI_WIRE_CONFIGURED_KEY", "acme-key");
    for api in ["openai", "anthropic"] {
        let stub = Stub::new(vec![sse(&[says("hi"), json!(DONE)])]);
        let extra = format!("model = \"some-model\"\napi = \"{api}\"\napi_key_env = \"AGENT_CLI_WIRE_CONFIGURED_KEY\"\n");
        let p = configured_keyless("acme", &stub.url, &extra);
        assert_eq!(p.name(), "acme", "{api}");
        assert_eq!(p.model(), "some-model", "{api}");
    }
}

#[tokio::test]
async fn a_configured_openai_sends_its_model_a_bearer_and_no_session_header() {
    std::env::set_var("AGENT_CLI_WIRE_CONFIGURED_KEY", "acme-key");
    let stub = Stub::new(vec![sse(&[says("hi"), json!(DONE)])]);
    let extra =
        "model = \"some-model\"\napi = \"openai\"\napi_key_env = \"AGENT_CLI_WIRE_CONFIGURED_KEY\"\n";
    let p = configured_keyless("acme", &format!("{}/v1", stub.url), extra);
    let events = ask(&*p, &[user("go")]).await;
    assert_eq!(text(&events), "hi");
    assert_eq!(stub.paths(), ["/v1/chat/completions"]);
    assert_eq!(stub.body(0)["model"], "some-model");
    assert_eq!(stub.authorization(0), Some("bearer acme-key".to_string()));
    // The key of no other section reaches it, and no header that belongs to a
    // known kind comes along.
    let seen = stub.seen.lock().unwrap()[0].1.clone();
    assert!(
        !seen.iter().any(|line| line.contains("x-api-key")),
        "{seen:?}"
    );
}

#[tokio::test]
async fn a_configured_keyless_openai_sends_no_authorization_at_all() {
    // A name no test sets: the section names no variable, so none is read,
    // but the keyless case must not depend on what other tests leave behind.
    std::env::remove_var("AGENT_CLI_WIRE_NEVER_SET_KEY");
    let stub = Stub::new(vec![sse(&[says("hi"), json!(DONE)])]);
    let extra = "model = \"some-model\"\napi = \"openai\"\n";
    let p = configured_keyless("acme", &format!("{}/v1", stub.url), extra);
    assert!(p.complete_stream(&[user("go")], &[]).await.is_ok());
    assert_eq!(stub.authorization(0), None, "no key, no header");
    assert_eq!(stub.body(0)["model"], "some-model");
}

#[tokio::test]
async fn a_configured_anthropic_sends_its_model_and_the_x_api_key() {
    std::env::set_var("AGENT_CLI_WIRE_CONFIGURED_KEY", "acme-key");
    let stub = Stub::new(vec![message(&[text_block("hi")], "end_turn")]);
    let extra = "model = \"other-maker-1\"\napi = \"anthropic\"\napi_key_env = \"AGENT_CLI_WIRE_CONFIGURED_KEY\"\n";
    let p = configured_keyless("acme", &stub.url, extra);
    let events = ask(&*p, &[user("go")]).await;
    assert_eq!(text(&events), "hi");
    assert_eq!(stub.paths(), ["/v1/messages"]);
    assert_eq!(stub.body(0)["model"], "other-maker-1");
    assert_eq!(stub.x_api_key(0), Some("acme-key".to_string()));
    assert!(
        stub.authorization(0).is_none(),
        "the Anthropic wire carries its key under its own header"
    );
}

#[tokio::test]
async fn a_configured_anthropic_without_a_key_is_refused_by_name_and_by_key() {
    std::env::remove_var("AGENT_CLI_TEST_UNSET_KEY");
    let stub = Stub::new(vec![]);
    let extra = "model = \"m\"\napi = \"anthropic\"\napi_key_env = \"AGENT_CLI_TEST_UNSET_KEY\"\n";
    let err = build_error("acme", &stub.url, extra).await;
    assert!(
        err.contains("acme") && err.contains("env var AGENT_CLI_TEST_UNSET_KEY not set"),
        "{err}"
    );
    assert!(err.contains("AGENT_CLI_TEST_UNSET_KEY"), "{err}");
}

#[tokio::test]
async fn a_blank_key_variable_is_refused_by_name_on_both_wires() {
    for (at, blank) in ["", " \t "].into_iter().enumerate() {
        let env = format!("AGENT_CLI_TEST_BLANK_KEY_{at}");
        std::env::set_var(&env, blank);
        for api in ["openai", "anthropic"] {
            let extra = format!("model = \"m\"\napi = \"{api}\"\napi_key_env = \"{env}\"\n");
            let stub = Stub::new(vec![]);
            let err = build_error(&format!("blank{at}"), &stub.url, &extra).await;
            assert!(err.contains("blank") && err.contains(&env), "{api}: {err}");
        }
        std::env::remove_var(&env);
    }
}

#[tokio::test]
async fn a_missing_key_of_a_configured_section_is_named_with_the_section() {
    for (extra, key) in [
        // The address below stands in for the base_url; the case without one
        // carries its own.
        ("api = \"openai\"", "model"),
        ("model = \"m\"\napi = \"openai\"", "base_url"),
        ("model = \"m\"", "api"),
        ("model = \"m\"\napi = \"grpc\"", "grpc"),
    ] {
        let stub = Stub::new(vec![]);
        let address = if key == "base_url" {
            String::new()
        } else {
            format!("base_url = \"{}\"\n", stub.url)
        };
        let src = format!("[provider]\nkind = \"claude\"\n[provider.acme]\n{address}{extra}\n");
        let mut cfg: Config = toml::from_str(&src).unwrap();
        cfg.apply_overrides(Some("acme"), None);
        let err = match crate::ai::build(&mut cfg, &ConfigSource::default()) {
            Ok(_) => panic!("{extra}: this must not build"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("[provider.acme]"), "{extra}: {err}");
        if key == "grpc" {
            assert!(err.contains("grpc"), "{err}");
        } else {
            assert!(err.contains(key), "{extra}: {err}");
        }
    }
}

/// The error to build the section named, the way a run of the program does.
async fn build_error(section_name: &str, url: &str, extra: &str) -> String {
    let src = format!(
        "[provider]\nkind = \"claude\"\n[provider.{section_name}]\nbase_url = \"{url}\"\n{extra}\n"
    );
    let mut cfg: Config = toml::from_str(&src).unwrap();
    cfg.apply_overrides(Some(section_name), None);
    match crate::ai::build(&mut cfg, &ConfigSource::default()) {
        Ok(_) => panic!("these sections build nothing"),
        Err(e) => e.to_string(),
    }
}

/// A name the program knows keeps its provider; a section of the user's own
/// beside it changes nothing about it.
#[tokio::test]
async fn a_known_kind_is_built_the_way_it_was_beside_a_configured_one() {
    let stub = Stub::new(vec![sse(&[says("hi"), json!(DONE)])]);
    let mut cfg: Config = toml::from_str(&format!(
        "[provider]\nkind = \"codex\"\n[provider.codex]\nbase_url = \"{}/v1\"\n[provider.acme]\nmodel = \"m\"\napi = \"openai\"\nbase_url = \"http://example.invalid\"\n",
        stub.url
    ))
    .unwrap();
    let p = crate::ai::build(&mut cfg, &ConfigSource::default()).unwrap();
    assert_eq!(p.name(), "codex");
    ask(&*p, &[user("go")]).await;
    assert_eq!(stub.body(0)["model"], "gpt-4.1", "the default stays");
}

#[tokio::test]
async fn a_section_without_api_keeps_its_load_and_builds_nothing() {
    // A section the program knows nothing of, without `api`: it loads, it is
    // kept, and it does nothing — the name still builds no provider, as it
    // always was.
    let mut cfg: Config = toml::from_str(
        "[provider]\nkind = \"hintless\"\n[provider.hintless]\nmodel = \"m\"\nbase_url = \"http://x\"\n",
    )
    .unwrap();
    assert!(cfg.provider.extras.contains_key("hintless"));
    assert!(cfg.provider_entry("hintless").is_none());
    let err = match crate::ai::build(&mut cfg, &ConfigSource::default()) {
        Ok(_) => panic!("this is no provider"),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("unknown provider kind") && err.contains("hintless"),
        "{err}"
    );
}

#[tokio::test]
async fn a_refusal_is_reported_under_the_configured_name() {
    // The openai wire prefixes the message with the name of the section.
    let stub = Stub::new(vec![sse(&[
        json!({"error": {"message": "overloaded"}}),
        json!(DONE),
    ])]);
    let extra =
        "model = \"m\"\napi = \"openai\"\napi_key_env = \"AGENT_CLI_WIRE_CONFIGURED_KEY\"\n";
    let p = configured("acme", &stub.url, extra);
    let events = ask(&*p, &[user("go")]).await;
    assert_eq!(
        errors(&events),
        ["[provider.acme] error: overloaded"],
        "{events:?}"
    );
    let mid = crate::ai::stream_mid_body(p.name(), p.model(), "boom");
    assert!(mid.contains("provider acme,"), "{mid}");
}

/// Two providers of the user's own in one file: each asks at its own address
/// with its own key, and nothing of the one reaches the other.
#[tokio::test]
async fn two_configured_providers_ask_their_own_address_with_their_own_key() {
    std::env::set_var("AGENT_CLI_WIRE_TEST_KEY", "wrong");
    std::env::set_var("AGENT_CLI_WIRE_TEST_KEY_TWO", "right");
    let stub = Stub::new(vec![sse(&[says("hi"), json!(DONE)])]);
    let extra =
        "model = \"m-one\"\napi = \"openai\"\napi_key_env = \"AGENT_CLI_WIRE_TEST_KEY_TWO\"\n";
    let p = configured("acme", &format!("{}/v1", stub.url), extra);
    let events = ask(&*p, &[user("go")]).await;
    assert_eq!(text(&events), "hi");
    assert_eq!(stub.authorization(0), Some("bearer right".to_string()));
    assert_eq!(stub.paths(), ["/v1/chat/completions"]);
    std::env::remove_var("AGENT_CLI_WIRE_TEST_KEY_TWO");
}

#[tokio::test]
async fn probe_build_blank_section() {
    let src = "[provider]\nkind = \"claude\"\n[provider.acme]\nbase_url = \"http://x\"\nmodel = \"m\"\napi = \"openai\"\napi_key_env = \"AGENT_CLI_PROBE_BLANK_WIRE\"\n";
    std::env::set_var("AGENT_CLI_PROBE_BLANK_WIRE", "  \t ");
    let mut cfg: Config = toml::from_str(src).unwrap();
    cfg.apply_overrides(Some("acme"), None);
    match crate::ai::build(&mut cfg, &ConfigSource::default()) {
        Ok(_) => println!("BUILT (blank accepted)"),
        Err(e) => println!("ERR: {e}"),
    }
    std::env::remove_var("AGENT_CLI_PROBE_BLANK_WIRE");
}

#[tokio::test]
async fn a_configured_anthropic_section_without_api_key_env_is_refused() {
    // The section names no variable, and the `ANTHROPIC_API_KEY` default of the
    // `claude` kind must not step in for a section that names another address.
    // The key of Anthropic's own service has to reach the address of the
    // section, so the construction fails before anything is asked.
    std::env::remove_var("ANTHROPIC_API_KEY");
    let stub = Stub::new(vec![]);
    let extra = "model = \"m\"\napi = \"anthropic\"\n";
    let err = build_error("acme", &stub.url, extra).await;
    assert!(err.contains("api_key_env"), "{err}");
    assert!(err.contains("[provider.acme]"), "{err}");
}

#[tokio::test]
async fn a_configured_anthropic_section_is_refused_with_anthropic_api_key_set() {
    // Even with the built-in variable of the `claude` kind in the environment
    // the section is refused: `from_section` asks for the key before the
    // variable of any kind is read, so the key of Anthropic's own service is
    // never sent to the address the section names.
    std::env::set_var("ANTHROPIC_API_KEY", "the-key-of-the-builtin-kind");
    let stub = Stub::new(vec![]);
    let extra = "model = \"m\"\napi = \"anthropic\"\n";
    let err = build_error("acme", &stub.url, extra).await;
    std::env::remove_var("ANTHROPIC_API_KEY");
    assert!(err.contains("api_key_env"), "{err}");
    assert!(err.contains("[provider.acme]"), "{err}");
}

#[tokio::test]
async fn a_configured_anthropic_section_without_api_key_env_is_refused_by_try_resolve_kind() {
    // The same refusal where the name is only resolved: the doctor asks here.
    let src = "[provider]\nkind = \"claude\"\n[provider.acme]\nmodel = \"m\"\nbase_url = \"http://example.invalid\"\napi = \"anthropic\"\n";
    let cfg: Config = toml::from_str(src).unwrap();
    let err = cfg
        .try_resolve_kind("acme")
        .expect_err("no api_key_env, no provider");
    let text = err.to_string();
    assert!(text.contains("api_key_env"), "{text}");
    assert!(text.contains("[provider.acme]"), "{text}");
}

#[tokio::test]
async fn the_claude_kind_still_takes_anthropic_api_key_without_api_key_env() {
    // The built-in `claude` kind keeps its default: no `api_key_env`, the
    // variable `ANTHROPIC_API_KEY` is read as it always was.
    std::env::set_var("ANTHROPIC_API_KEY", "builtin-key");
    let stub = Stub::new(vec![message(&[text_block("hi")], "end_turn")]);
    let mut cfg: Config = toml::from_str(&format!(
        "[provider]\nkind = \"claude\"\n[provider.claude]\nbase_url = \"{}\"\n",
        stub.url
    ))
    .unwrap();
    let p = crate::ai::build(&mut cfg, &ConfigSource::default())
        .unwrap_or_else(|e| panic!("the built-in kind keeps its default: {e}"));
    let events = ask(&*p, &[user("go")]).await;
    std::env::remove_var("ANTHROPIC_API_KEY");
    assert_eq!(text(&events), "hi");
    assert_eq!(stub.x_api_key(0), Some("builtin-key".to_string()));
}

#[test]
fn a_configured_request_timeout_secs_reaches_the_http_client_of_both_wires() {
    // The seconds of the section become the total timeout of the client: what
    // the documents say of `request_timeout_secs` of a configured section.
    // No request is sent: the client's own debug naming is what is asked, and
    // reqwest prints the total timeout of a built client in it.
    for api in ["openai", "anthropic"] {
        let section = format!(
            "[provider]\nkind = \"claude\"\n[provider.acme]\nmodel = \"m\"\nbase_url = \"http://127.0.0.1:9\"\napi = \"{api}\"\napi_key_env = \"AGENT_CLI_WIRE_CONFIGURED_TIMEOUT_KEY\"\nrequest_timeout_secs = 5\n"
        );
        std::env::set_var("AGENT_CLI_WIRE_CONFIGURED_TIMEOUT_KEY", "k");
        let mut cfg: Config = toml::from_str(&section).unwrap();
        cfg.apply_overrides(Some("acme"), None);
        let p = crate::ai::build(&mut cfg, &ConfigSource::default())
            .unwrap_or_else(|e| panic!("{api}: {e}"));
        let shown = format!("{:?}", p.client_debug());
        std::env::remove_var("AGENT_CLI_WIRE_CONFIGURED_TIMEOUT_KEY");
        assert!(
            shown.contains("TotalTimeout: 5s"),
            "{api}: the five seconds are not the client's timeout: {shown}"
        );
        assert!(
            !shown.contains("900s"),
            "{api}: the default is in the way: {shown}"
        );
    }
}

#[test]
fn a_configured_section_without_request_timeout_secs_keeps_the_default() {
    for api in ["openai", "anthropic"] {
        let section = format!(
            "[provider]\nkind = \"claude\"\n[provider.acme]\nmodel = \"m\"\nbase_url = \"http://127.0.0.1:9\"\napi = \"{api}\"\napi_key_env = \"AGENT_CLI_WIRE_CONFIGURED_TIMEOUT_KEY\"\n"
        );
        std::env::set_var("AGENT_CLI_WIRE_CONFIGURED_TIMEOUT_KEY", "k");
        let mut cfg: Config = toml::from_str(&section).unwrap();
        cfg.apply_overrides(Some("acme"), None);
        let p = crate::ai::build(&mut cfg, &ConfigSource::default())
            .unwrap_or_else(|e| panic!("{api}: {e}"));
        let shown = format!("{:?}", p.client_debug());
        std::env::remove_var("AGENT_CLI_WIRE_CONFIGURED_TIMEOUT_KEY");
        assert!(
            shown.contains("TotalTimeout: 900s"),
            "{api}: the default has gone missing: {shown}"
        );
    }
}

// ── the four kinds built by the configured construction ───────────────────

/// The kinds the table of built-in defaults names, each with the section lines
/// `extra`. Every one of them is a provider of a section of the user's own as
/// far as the construction is concerned: `ai::build` resolves the kind, lays
/// the defaults of the table over what the section leaves unset, and hands the
/// whole thing to the same builder a `[provider.<name>]` section takes.
async fn table_kind_builds_from_its_section(kind: &str, extra: &str) {
    // The cloud kinds name this variable in their section (CLOUD); set it
    // here, so the case does not depend on another test having run first.
    std::env::set_var("AGENT_CLI_WIRE_TEST_KEY", "k");
    let stub = Stub::new(vec![sse(&[says("hi"), json!(DONE)])]);
    let body = format!(
        "[provider]\nkind = \"{kind}\"\n[provider.\"{kind}\"]\nbase_url = \"{}\"\n{extra}\n",
        stub.url
    );
    let mut cfg: Config = toml::from_str(&body).unwrap();
    let p = crate::ai::build(&mut cfg, &ConfigSource::default()).unwrap();
    assert_eq!(p.name(), kind, "{kind}: the name stays the kind");
    let events = ask(&*p, &[user("go")]).await;
    assert_eq!(text(&events), "hi", "{kind}");
}

#[tokio::test]
async fn the_kind_of_the_table_builds_and_answers_under_its_name() {
    for (kind, extra) in CHAT {
        if kind == "opencode" {
            // No kind of the table: it keeps its own construction and address.
            continue;
        }
        table_kind_builds_from_its_section(kind, extra).await;
    }
}

/// `kind` chosen with the key alone, no section at all: the defaults of the
/// table are what the provider reports. No request is sent and no key is read
/// for the three kinds that name none; coralbricks' variable is asked about by
/// `resolve_kind` alone, which reads nothing from the environment.
#[test]
fn the_kind_alone_takes_the_defaults_of_the_table() {
    for (kind, model, base_url, key) in [
        ("strata", "strata", "http://127.0.0.1:8080/v1", None),
        ("maya", "maya", "http://127.0.0.1:8080/v1", None),
        (
            "coralbricks",
            "coralbricks/glm-5.4-value",
            "https://inference.coralbricks.ai/v1",
            Some("CORALBRICKS_API_KEY"),
        ),
        // The address of the table, with the `/v1` the rule of the table puts
        // behind the pathless default.
        ("llama.cpp", "default", "http://127.0.0.1:8080/v1", None),
    ] {
        let cfg: Config = toml::from_str(&format!("[provider]\nkind = \"{kind}\"\n")).unwrap();
        let resolved = match cfg.resolve_kind(kind) {
            Some(crate::config::ResolvedKind::Configured(resolved)) => resolved,
            other => panic!("{kind}: {other:?}"),
        };
        assert_eq!(resolved.name, kind, "{kind}");
        assert_eq!(resolved.model, model, "{kind}: the model of the table");
        assert_eq!(
            resolved.base_url, base_url,
            "{kind}: the address of the table"
        );
        assert_eq!(resolved.wire, crate::config::Wire::OpenAi, "{kind}");
        assert_eq!(
            resolved.api_key_env.as_deref(),
            key,
            "{kind}: the variable of the table"
        );
    }
}

/// Each key written into the section wins over the default of the table, and
/// the address of a kind with a rule is read as the same one the kind alone
/// produces. No request is sent: the client's debug names the timeout, and the
/// request is asked about in its own test.
#[test]
fn each_key_written_into_the_section_wins_over_the_table() {
    for (kind, lines, model, key) in [
        ("strata", "model = \"own\"", Some("own"), None),
        (
            "maya",
            "api_key_env = \"OWN_VAR\"",
            Some("maya"),
            Some("OWN_VAR"),
        ),
        (
            "coralbricks",
            "model = \"own\"",
            Some("own"),
            Some("CORALBRICKS_API_KEY"),
        ),
        (
            "llama.cpp",
            "model = \"own\"\ntop_k = 80",
            Some("own"),
            None,
        ),
    ] {
        let cfg: Config = toml::from_str(&format!(
            "[provider]\nkind = \"{kind}\"\n[provider.\"{kind}\"]\n{lines}\n"
        ))
        .unwrap();
        let resolved = match cfg.resolve_kind(kind) {
            Some(crate::config::ResolvedKind::Configured(c)) => c,
            other => panic!("{kind}: {other:?}"),
        };
        assert_eq!(resolved.name, kind, "{kind}");
        assert_eq!(resolved.model, model.unwrap(), "{kind}: {lines}");
        if let Some(key) = key {
            assert_eq!(
                resolved.api_key_env.as_deref(),
                Some(key),
                "{kind}: {lines}"
            );
        }
    }
}

/// llama.cpp's address, and its alone: whatever the section says, the request
/// goes to the `/v1/chat/completions` of it, so no address the file names and
/// none `kind = "llama.cpp"` alone puts there is doubled.
#[tokio::test]
async fn llamacpp_addresses_are_read_by_the_one_rule() {
    // A written address without a path — what the generated file and the
    // documents have, a trailing `/` included — gets the `/v1`, as the kind
    // alone produces it. One with the `/v1` in it, and one with a path of
    // another shape, are kept as they are.
    for (extra, path) in [
        ("written", "/v1/chat/completions"),
        ("written_v1", "/v1/chat/completions"),
        ("written_slash", "/v1/chat/completions"),
        ("written_agent", "/v1/agent/chat/completions"),
    ] {
        let stub = Stub::new(vec![sse(&[says("hi"), json!(DONE)])]);
        let extra = match extra {
            "written" => format!("base_url = \"{}\"", stub.url),
            "written_v1" => format!("base_url = \"{}/v1\"", stub.url),
            "written_slash" => format!("base_url = \"{}/\"", stub.url),
            "written_agent" => format!("base_url = \"{}/v1/agent\"", stub.url),
            _ => unreachable!(),
        };
        let body = format!("[provider]\nkind = \"llama.cpp\"\n[provider.\"llama.cpp\"]\n{extra}\n");
        let mut cfg: Config = toml::from_str(&body).unwrap();
        let p = crate::ai::build(&mut cfg, &ConfigSource::default()).unwrap();
        ask(&*p, &[user("go")]).await;
        assert_eq!(stub.paths(), [path], "{extra}");
    }
    // The default of the table is the same address the written one without a
    // path resolves to, with a section and without one.
    for section in ["", "[provider.\"llama.cpp\"]\n"] {
        let cfg: Config =
            toml::from_str(&format!("[provider]\nkind = \"llama.cpp\"\n{section}")).unwrap();
        let resolved = match cfg.resolve_kind("llama.cpp") {
            Some(crate::config::ResolvedKind::Configured(resolved)) => resolved,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            resolved.base_url, "http://127.0.0.1:8080/v1",
            "{section:?}: the address of the kind"
        );
    }
    // A query the section has written is what it has written, and no `/v1` is
    // put behind it: the shape of the address is the one kept.
    let cfg: Config = toml::from_str(
        "[provider]\nkind = \"llama.cpp\"\n[provider.\"llama.cpp\"]\nbase_url = \"http://127.0.0.1:8080?x=1\"\n",
    )
    .unwrap();
    let resolved = match cfg.resolve_kind("llama.cpp") {
        Some(crate::config::ResolvedKind::Configured(resolved)) => resolved,
        other => panic!("{other:?}"),
    };
    assert_eq!(resolved.base_url, "http://127.0.0.1:8080?x=1");
}

/// The request of each of the four on the stand-in server: the address as its
/// section names it, the model of the table, the key of it, and no sampling
/// key when none is written. The section writes the address without the `/v1`
/// The variable llama.cpp's section names is the authentication of the
/// request, as it was before the kind was built the configured way: a value in
/// it rides with the request, and a blank one is no key — the build refuses it
/// naming the variable, as it does for the kinds of the wire it speaks.
#[tokio::test]
async fn the_llamacpp_sends_its_written_key_and_refuses_a_blank_one() {
    const VAR: &str = "AGENT_CLI_WIRE_LLAMACPP_KEY";
    std::env::set_var(VAR, "llama-key");
    let stub = Stub::new(vec![sse(&[says("hi"), json!(DONE)])]);
    let body = format!(
        "[provider]\nkind = \"llama.cpp\"\n[provider.\"llama.cpp\"]\nbase_url = \"{}\"\napi_key_env = \"{VAR}\"\n",
        stub.url
    );
    let mut cfg: Config = toml::from_str(&body).unwrap();
    let p = crate::ai::build(&mut cfg, &ConfigSource::default())
        .unwrap_or_else(|e| panic!("a written key builds: {e}"));
    ask(&*p, &[user("go")]).await;
    assert_eq!(
        stub.authorization(0),
        Some("bearer llama-key".to_string()),
        "the written key is the authentication of the request, as it always was"
    );
    // A blank value is no key: the variable is named, and the start is refused
    // under its name.
    std::env::set_var(VAR, "  ");
    let mut cfg: Config = toml::from_str(&body).unwrap();
    let err = match crate::ai::build(&mut cfg, &ConfigSource::default()) {
        Ok(_) => panic!("a blank variable is no key the request can carry"),
        Err(e) => e.to_string(),
    };
    std::env::remove_var(VAR);
    assert!(
        err.contains(&format!("env var {VAR} not set")) && err.contains("llama.cpp"),
        "{err}"
    );
}

/// llama.cpp's table entry puts behind it, so all four end at
/// `{base}/v1/chat/completions`.
#[tokio::test]
async fn the_requests_of_the_four_kinds_are_what_the_defaults_say() {
    for (kind, model, key, section) in [
        ("strata", "strata", false, "[provider.strata]\n"),
        ("maya", "maya", false, "[provider.maya]\n"),
        (
            "coralbricks",
            "coralbricks/glm-5.4-value",
            true,
            "[provider.coralbricks]\napi_key_env = \"AGENT_CLI_WIRE_KINDS_KEY\"\n",
        ),
        ("llama.cpp", "default", false, "[provider.\"llama.cpp\"]\n"),
    ] {
        std::env::set_var("AGENT_CLI_WIRE_KINDS_KEY", "k");
        let stub = Stub::new(vec![sse(&[says("hi"), json!(DONE)])]);
        let body = format!(
            "[provider]\nkind = \"{kind}\"\n{section}base_url = \"{}/v1\"\n",
            stub.url
        );
        let mut cfg: Config = toml::from_str(&body).unwrap();
        let p = crate::ai::build(&mut cfg, &ConfigSource::default())
            .unwrap_or_else(|e| panic!("{kind}: {e}"));
        let events = ask(&*p, &[user("go")]).await;
        assert_eq!(text(&events), "hi", "{kind}");
        assert_eq!(stub.paths(), ["/v1/chat/completions"], "{kind}");
        assert_eq!(stub.body(0)["model"], model, "{kind}");
        // The key of the kind, and no other: coralbricks names its variable,
        // the keyless kinds send no header at all.
        let sent_key = if key {
            Some("bearer k".to_string())
        } else {
            None
        };
        assert_eq!(stub.authorization(0), sent_key, "{kind}");
        let sent = stub.body(0);
        for sampling in [
            "max_tokens",
            "top_k",
            "top_p",
            "min_p",
            "repeat_penalty",
            "repeat_last_n",
            "seed",
        ] {
            assert!(
                sent.get(sampling).is_none(),
                "{kind}: nothing written, nothing sent: {sampling}"
            );
        }
    }
    std::env::remove_var("AGENT_CLI_WIRE_KINDS_KEY");
}

/// A sampling key written in the section reaches the request with the same
/// name as before — all seven of them, as far as the section names one — and
/// the ones absent from it are not sent. A configured provider on the openai
/// wire sends them the same way, one on the anthropic wire none. Nothing is
/// written into a section of the kinds that the tests before this one have
/// left out: `temperature` of the llama.cpp section is the one key of the
/// wire the four carry that the earlier test left at its default.
#[tokio::test]
async fn sampling_keys_of_the_section_are_sent_where_the_wire_takes_them() {
    const KEY: &str = "AGENT_CLI_WIRE_SAMPLING_KEY";
    std::env::set_var(KEY, "k");
    for (kind, section, api) in [
        // llama.cpp: the kind whose section the documents describe them in.
        ("llama.cpp", "[provider.\"llama.cpp\"]\n", ""),
        // A provider of the user's own on the same wire.
        (
            "acme-openai",
            "[provider.acme-openai]\n",
            "api = \"openai\"\napi_key_env = \"AGENT_CLI_WIRE_SAMPLING_KEY\"\n",
        ),
        // And one on the other wire, which sends none of them.
        (
            "acme-anthropic",
            "[provider.acme-anthropic]\n",
            "api = \"anthropic\"\napi_key_env = \"AGENT_CLI_WIRE_SAMPLING_KEY\"\n",
        ),
    ] {
        let stub = Stub::new(vec![sse(&[says("hi"), json!(DONE)])]);
        let kind_section = if kind.starts_with("acme") {
            format!("base_url = \"{}\"\nmodel = \"m\"\n{api}", stub.url)
        } else {
            format!("base_url = \"{}\"\n{api}", stub.url)
        };
        let body = format!(
            "[provider]\nkind = \"{kind}\"\n{section}{kind_section}\
             max_tokens = 1024\ntemperature = 0.2\ntop_k = 80\ntop_p = 0.95\n\
             min_p = 0.05\nrepeat_penalty = 1.05\nrepeat_last_n = 64\nseed = 7\n"
        );
        let mut cfg: Config = toml::from_str(&body).unwrap();
        let p = crate::ai::build(&mut cfg, &ConfigSource::default())
            .unwrap_or_else(|e| panic!("{kind}: {e}"));
        ask(&*p, &[user("go")]).await;
        let sent = stub.body(0);
        if kind.ends_with("anthropic") {
            for sampling in [
                // The keys of the llama.cpp server that are no key of the
                // anthropic wire: the sampling of the model, which
                // `ClaudeProvider` has nothing to say of.
                "top_k",
                "top_p",
                "min_p",
                "repeat_penalty",
                "repeat_last_n",
                "seed",
            ] {
                assert!(
                    sent.get(sampling).is_none(),
                    "{kind}: the anthropic wire sends no sampling key: {sampling}"
                );
            }
        } else {
            for (key, value) in [
                ("max_tokens", json!(1024)),
                ("temperature", json!(0.2_f32)),
                ("top_k", json!(80)),
                ("top_p", json!(0.95_f32)),
                ("min_p", json!(0.05_f32)),
                ("repeat_penalty", json!(1.05_f32)),
                ("repeat_last_n", json!(64)),
                ("seed", json!(7)),
            ] {
                assert_eq!(sent[key], value, "{kind}");
            }
        }
    }
    std::env::remove_var(KEY);
}

// ── The kind `codex` keeps its v0.80.0 body ───────────────────────────────

/// `kind = "codex"` is not one of the four kinds the table serves: it stays on
/// the construction it has always had, and its body is the v0.80.0 one —
/// `model`, `stream`, `messages`, `tools` and the `temperature` when written.
/// None of the seven sampling keys is sent by it, `max_tokens` included:
/// nothing on this wire reads `[provider.codex] max_tokens`.
#[tokio::test]
async fn codex_with_sampling_keys_sends_the_body_it_always_sent() {
    let stub = Stub::new(vec![sse(&[says("hi"), json!(DONE)])]);
    let body = format!(
        "[provider]\nkind = \"codex\"\n[provider.codex]\nbase_url = \"{}\"\n\
         max_tokens = 1024\ntemperature = 0.2\ntop_k = 80\ntop_p = 0.95\n\
         min_p = 0.05\nrepeat_penalty = 1.05\nrepeat_last_n = 64\nseed = 7\n",
        stub.url
    );
    let mut cfg: Config = toml::from_str(&body).unwrap();
    let p = crate::ai::build(&mut cfg, &ConfigSource::default())
        .unwrap_or_else(|e| panic!("codex: {e}"));
    assert_eq!(p.name(), "codex");
    ask(&*p, &[user("go")]).await;
    // The keys v0.80.0 sent, and no other: the key set of the body is told by
    // name in full, so a key the change would add has the assertion fail on it.
    let sent = stub.body(0);
    let object = sent.as_object().unwrap();
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["messages", "model", "stream", "temperature", "tools"],
        "codex keeps the v0.80.0 body: {sent}"
    );
    assert_eq!(sent["model"], json!("gpt-4.1"));
    assert_eq!(sent["stream"], json!(true));
    assert_eq!(sent["messages"], json!([{"role": "user", "content": "go"}]));
    assert_eq!(sent["tools"][0]["function"]["name"], json!("bash"));
    assert_eq!(sent["temperature"], json!(0.2_f32));
}

/// A written sampling key reaches the request only by the construction that
/// sends them. A provider of the user's own and each of the four kinds arrive
/// at their body through it — `llama.cpp` under its name is the one the
/// documents' table tells the keys of — and `codex`, built by `from_config`,
/// by the one of the wire as it was.
#[tokio::test]
async fn sampling_keys_reach_the_bodies_of_the_four_and_of_a_configured_one() {
    for (kind, section, api, model) in [
        // The kind whose section the documents tell the keys in.
        ("llama.cpp", "[provider.\"llama.cpp\"]\n", "", "default"),
        // A provider of the user's own on the same wire.
        (
            "acme-openai",
            "[provider.acme-openai]\n",
            "api = \"openai\"\n",
            "m",
        ),
    ] {
        let stub = Stub::new(vec![sse(&[says("hi"), json!(DONE)])]);
        let body = format!(
            "[provider]\nkind = \"{kind}\"\n{section}base_url = \"{}\"\napi_key_env = \
             \"AGENT_CLI_WIRE_TEST_KEY\"\nmodel = \"{model}\"\n{api}\
             max_tokens = 1024\ntemperature = 0.2\ntop_k = 80\ntop_p = 0.95\n\
             min_p = 0.05\nrepeat_penalty = 1.05\nrepeat_last_n = 64\nseed = 7\n",
            stub.url
        );
        let mut cfg: Config = toml::from_str(&body).unwrap();
        std::env::set_var("AGENT_CLI_WIRE_TEST_KEY", "k");
        let p = crate::ai::build(&mut cfg, &ConfigSource::default())
            .unwrap_or_else(|e| panic!("{kind}: {e}"));
        ask(&*p, &[user("go")]).await;
        let sent = stub.body(0);
        for (key, value) in [
            ("max_tokens", json!(1024)),
            ("temperature", json!(0.2_f32)),
            ("top_k", json!(80)),
            ("top_p", json!(0.95_f32)),
            ("min_p", json!(0.05_f32)),
            ("repeat_penalty", json!(1.05_f32)),
            ("repeat_last_n", json!(64)),
            ("seed", json!(7)),
        ] {
            assert_eq!(sent[key], value, "{kind}");
        }
    }
    std::env::remove_var("AGENT_CLI_WIRE_TEST_KEY");
}

/// The keys a section does not name are not sent: each one left out alone from
/// `[provider."llama.cpp"]`, the wire it shares with the four, stays out of the
/// body.
#[tokio::test]
async fn a_sampling_key_left_out_of_the_section_is_not_sent() {
    let all = [
        "max_tokens = 1024",
        "temperature = 0.2",
        "top_k = 80",
        "top_p = 0.95",
        "min_p = 0.05",
        "repeat_penalty = 1.05",
        "repeat_last_n = 64",
        "seed = 7",
    ];
    let names = [
        "max_tokens",
        "temperature",
        "top_k",
        "top_p",
        "min_p",
        "repeat_penalty",
        "repeat_last_n",
        "seed",
    ];
    for (at, absent) in names.iter().enumerate() {
        let written: Vec<&str> = all
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != at)
            .map(|(_, line)| *line)
            .collect();
        let stub = Stub::new(vec![sse(&[says("hi"), json!(DONE)])]);
        let body = format!(
            "[provider]\nkind = \"llama.cpp\"\n[provider.\"llama.cpp\"]\nbase_url = \"{}\"\n{}\n",
            stub.url,
            written.join("\n")
        );
        let mut cfg: Config = toml::from_str(&body).unwrap();
        let p = crate::ai::build(&mut cfg, &ConfigSource::default())
            .unwrap_or_else(|e| panic!("{absent}: {e}"));
        ask(&*p, &[user("go")]).await;
        let sent = stub.body(0);
        assert!(
            sent.get(absent).is_none(),
            "{absent}: left out of the section, out of the body"
        );
        // The ones beside it are there.
        for name in names.iter().filter(|n| *n != absent) {
            assert!(
                sent.get(*name).is_some(),
                "{absent}: {name} written into the section is in the body"
            );
        }
    }
}

/// A section of one of the four that names another wire than the kind's: an
/// error that names the section, the word and the wire of the kind.
#[test]
fn a_section_of_one_of_the_four_with_another_wire_is_named() {
    for kind in ["strata", "maya", "coralbricks", "llama.cpp"] {
        let body =
            format!("[provider]\nkind = \"{kind}\"\n[provider.\"{kind}\"]\napi = \"anthropic\"\n");
        let mut cfg: Config = toml::from_str(&body).unwrap();
        let err = match crate::ai::build(&mut cfg, &ConfigSource::default()) {
            Ok(_) => panic!("{kind}: the anthropic wire is not the kind's"),
            Err(e) => e.to_string(),
        };
        assert!(
            err.contains(&format!("[provider.{kind}]"))
                && err.contains("api \"anthropic\"")
                && err.contains("not \"openai\""),
            "{kind}: {err}"
        );
    }
    // And the word the kind itself speaks is taken: the section stays the kind.
    let body = "[provider]\nkind = \"strata\"\n[provider.strata]\napi = \"openai\"\n".to_string();
    let mut cfg: Config = toml::from_str(&body).unwrap();
    let p = crate::ai::build(&mut cfg, &ConfigSource::default()).unwrap();
    assert_eq!(p.name(), "strata");
}

/// CoralBricks without its variable: the construction fails naming it, as it
/// always has. The variable is taken out of the environment first — it may be
/// set for the process this test binary runs in, where the key would be read
/// and the provider built.
#[test]
fn coralbricks_without_its_variable_is_named() {
    std::env::remove_var("CORALBRICKS_API_KEY");
    let body = "[provider]\nkind = \"coralbricks\"\n[provider.coralbricks]\n\n".to_string();
    let mut cfg: Config = toml::from_str(&body).unwrap();
    let err = match crate::ai::build(&mut cfg, &ConfigSource::default()) {
        Ok(_) => panic!("the variable is the key"),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("CORALBRICKS_API_KEY") && err.contains("coralbricks"),
        "{err}"
    );
}

/// The rule is llama.cpp's alone: a pathless address written into a section of
/// another kind stays without the `/v1`, as that kind keeps it.
#[test]
fn the_address_rule_of_llamacpp_reaches_no_other_kind() {
    for kind in ["strata", "maya", "coralbricks"] {
        let cfg: Config = toml::from_str(&format!(
            "[provider]\nkind = \"{kind}\"\n[provider.{kind}]\nbase_url = \"http://127.0.0.1:9\"\n"
        ))
        .unwrap();
        let resolved = match cfg.resolve_kind(kind) {
            Some(crate::config::ResolvedKind::Configured(resolved)) => resolved,
            other => panic!("{kind}: {other:?}"),
        };
        assert_eq!(
            resolved.base_url, "http://127.0.0.1:9",
            "{kind}: no rule of llama.cpp"
        );
    }
}
