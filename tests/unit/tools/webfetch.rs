use super::*;

#[test]
fn html_to_text_strips_tags() {
    let html = "<html><head><script>bad()</script></head><body><p>Hello <b>world</b> &amp; friends</p></body></html>";
    let t = html_to_text(html);
    assert!(t.contains("Hello world & friends"));
    assert!(!t.contains("bad()"));
    assert!(!t.contains("<"));
}

#[test]
fn html_to_text_collapses_whitespace() {
    let html = "<p>a</p>\n\n\n<p>b</p>";
    let t = html_to_text(html);
    assert!(!t.contains("\n\n\n"));
}

/// A server that accepts, answers headers, and then never completes the
/// body must surface as "timed out" within the bounded window — the
/// pin for the fetch timeout's reason to exist (a stall here used to
/// park the whole turn, and with it every queued prompt behind it).
#[tokio::test]
async fn http_body_times_out_on_a_stalled_body() {
    use std::io::Write;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/html\r\n\r\n<html>half</")
            .unwrap();
        sock.flush().unwrap();
        // Hold the connection open forever: the body never completes, and
        // the thread is parked rather than shut down so the client's
        // timeout — not this thread's death — is what ends the exchange
        // deterministically. The handle is never joined; detaching it
        // leaves one parked thread behind for the test binary's lifetime.
        loop {
            std::thread::park();
        }
    });
    let started = std::time::Instant::now();
    let out = http_body(&format!("http://127.0.0.1:{port}/"), Duration::from_secs(1)).await;
    let elapsed = started.elapsed();
    // The 1 s window is 60x smaller than the production constant; the
    // generous wall-clock bound only excludes an unbounded hang (what the
    // call did before the timeout), not scheduling jitter under a fully
    // parallel test run.
    assert!(
        elapsed < Duration::from_secs(30),
        "expected the bounded timeout to fire, took {elapsed:?}"
    );
    let message = if let Err(e) = out {
        e.to_string()
    } else {
        panic!("expected the stalled body to fail, not succeed")
    };
    // reqwest reports the elapsed timeout as a request/body error; the
    // assertion that matters is only that the call ENDED bounded and with
    // the fetch-failed report instead of hanging.
    assert!(
        message.contains("fetch failed") || message.contains("read failed"),
        "expected the bounded fetch to fail, got {message}"
    );
    std::mem::forget(server); // parked; never joined
}

/// The rules and the user have only seen the first address.
#[tokio::test]
async fn a_redirect_is_followed_on_the_same_host_only() {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = asked.clone();
    // Ends with the test process.
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut reader = BufReader::new(stream.unwrap());
            let mut lines = Vec::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                lines.push(line);
            }
            let path = lines[0].split(' ').nth(1).unwrap().to_string();
            let (status, to) = match path.as_str() {
                "/near" => (302, "/page".to_string()),
                "/far" => (302, format!("http://localhost:{port}/secret")),
                "/both" => (307, "/far".to_string()),
                "/loop" => (302, "/loop".to_string()),
                "/file" => (302, "file:///etc/passwd".to_string()),
                "/long" => (302, format!("https://x.test/{}", "x".repeat(60_000))),
                "/choice" => (300, "/page".to_string()),
                "/same" => (304, format!("http://localhost:{port}/secret")),
                _ => (200, String::new()),
            };
            log.lock().unwrap().push(path);
            let _ = write!(
                reader.get_mut(),
                "HTTP/1.1 {status} X\r\nlocation: {to}\r\ncontent-type: text/plain\r\n\
                     content-length: 4\r\nconnection: close\r\n\r\nbody"
            );
        }
    });
    let get = |path: &str| {
        let url = format!("http://127.0.0.1:{port}{path}");
        async move { http_body(&url, Duration::from_secs(10)).await }
    };
    assert_eq!(get("/near").await.unwrap(), "body");
    for path in ["/far", "/both"] {
        let why = get(path).await.unwrap_err().to_string();
        assert!(
            why.contains(&format!("redirects to http://localhost:{port}/secret")),
            "{why}"
        );
    }
    assert!(get("/loop").await.is_err());
    for path in ["/file", "/long"] {
        let why = get(path).await.unwrap_err().to_string();
        assert!(
            why.contains("not followed") && !why.contains("Call"),
            "{why}"
        );
        assert!(why.len() < 3_000, "{}", why.len());
    }
    let why = get("/choice").await.unwrap_err().to_string();
    assert!(
        why.starts_with("HTTP 300") && why.ends_with("body"),
        "{why}"
    );
    let why = get("/same").await.unwrap_err().to_string();
    assert!(why.starts_with("HTTP 304"), "{why}");
    let asked = asked.lock().unwrap();
    assert!(!asked.iter().any(|path| path == "/secret"), "{asked:?}");
}

#[tokio::test]
async fn a_limit_inside_a_character_does_not_split_it() {
    let dir = tempfile::tempdir().unwrap();
    let page = dir.path().join("page.txt");
    std::fs::write(&page, "あ".repeat(11_000)).unwrap();
    let out = WebFetchTool
        .invoke(
            json!({"url": format!("file://{}", page.display()), "prompt": "p"}),
            &crate::tools::tests::test_ctx(),
        )
        .await
        .unwrap();
    let cut = format!("prompt: p\n\n{}\n...[truncated]", "あ".repeat(10_666));
    assert_eq!(out.content, cut);
}
