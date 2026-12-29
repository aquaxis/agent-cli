use super::*;
use crate::tools::tests::test_ctx as ctx;

fn cfg() -> Config {
    toml::from_str(
        r#"
[provider]
kind = "claude"
[tools]
enabled = ["websearch"]
"#,
    )
    .unwrap()
}

#[tokio::test]
async fn websearch_unconfigured_returns_err() {
    let tool = WebSearchTool::new(cfg());
    let out = tool.invoke(json!({"query": "rust"}), &ctx()).await.unwrap();
    assert!(!out.ok);
    assert!(out.content.contains("not configured"));
}

/// The pin for the search bound's reason to exist: the turn model is
/// strictly serial, so a search endpoint that accepts and then stalls
/// forever must end the exchange with the bound firing instead of holding
/// the head of the queue immortally — the shape webfetch's bound closed
/// in v0.27.0; websearch was the one tool wait left unbounded.
///
/// The stub first READS a request byte (an immediate write would race
/// hyper's still-in-flight request and can cancel the connection before
/// the bound can matter), then declares a body length it never finishes
/// writing: the body read — the thing the bound exists for — is the only
/// way out. Two assertions make the test impossible to satisfy by luck:
/// the exchange must last at least ~the bound window (an instant error
/// means the bound never mattered) and must end inside the wall-clock
/// fence (the pre-bound behavior was an immortal call), plus the
/// caller-facing error text must survive.
#[tokio::test]
async fn search_exchange_times_out_on_a_stalled_endpoint() {
    use std::io::{Read, Write};
    use std::time::Instant;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        // Wait for the request before answering (no early-response race).
        let mut first = [0u8; 1];
        let _ = sock.read(&mut first);
        sock.write_all(
            b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 100\r\n\r\n{\"res",
        )
        .unwrap();
        sock.flush().unwrap();
        // Hold the rest of the declared body forever: the thread parks
        // rather than shuts down, so the client's bound — not this
        // thread's death — is what ends the exchange. Never joined; one
        // parked thread for the test binary's lifetime.
        loop {
            std::thread::park();
        }
    });
    let _ = server;
    let started = Instant::now();
    // The 10 s fence turns the pre-bound shape (an immortal call) into a
    // test failure instead of a hung run.
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        search_exchange(
            &format!("http://127.0.0.1:{port}/"),
            json!({"api_key": "k", "query": "q"}),
            Duration::from_secs(1),
        ),
    )
    .await;
    let elapsed = started.elapsed();
    let out = out.expect("the exchange must end inside the wall-clock fence");
    // The 1 s window here is 60x smaller than the production constant;
    // the floor excludes instant errors (the bound never fired), the
    // generous ceiling excludes scheduling jitter, not a hang.
    assert!(
        elapsed >= Duration::from_millis(900),
        "expected the bound to fire, not an instant error; took {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(30),
        "expected the bounded timeout, took {elapsed:?}"
    );
    let message = if let Err(e) = out {
        e
    } else {
        panic!("expected the stalled endpoint to fail, not succeed")
    };
    assert!(
        message.contains("websearch request failed") || message.contains("websearch read failed"),
        "the caller-facing text must survive: {message}"
    );
}
