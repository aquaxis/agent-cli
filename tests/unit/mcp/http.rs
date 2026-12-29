use super::*;
use std::io::{Read, Write};

/// The reply counts however its lines end, also when the body ends with it.
#[tokio::test]
async fn the_reply_is_found_whatever_ends_its_lines() {
    let reply = r#"data: {"jsonrpc":"2.0","id":7,"result":{"ok":true}}"#;
    for end in ["\n\n", "\r\n\r\n", "\r\n", "\n", ""] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let body = format!("event: message\r\n{reply}{end}");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut seen = Vec::new();
            let mut buf = [0; 1024];
            while !seen.ends_with(b"{}") {
                let n = stream.read(&mut buf).unwrap();
                assert!(n > 0);
                seen.extend_from_slice(&buf[..n]);
            }
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let config: McpServerConfig = toml::from_str(&format!(
            "name = \"s\"\ntransport = \"http\"\nurl = \"{url}\""
        ))
        .unwrap();
        let transport = HttpTransport::new(&config).unwrap();
        let got = transport
            .request(7, &serde_json::json!({}), Duration::from_secs(10))
            .await;
        assert_eq!(got.unwrap()["ok"], true, "{end:?}");
        server.join().unwrap();
    }
}

#[tokio::test]
async fn a_character_split_across_chunks_arrives_whole() {
    let body = r#"data: {"jsonrpc":"2.0","id":7,"result":{"text":"節末"}}"#;
    let cut = body.find('節').unwrap() + 1;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut seen = Vec::new();
        let mut buf = [0; 1024];
        while !seen.ends_with(b"{}") {
            let n = stream.read(&mut buf).unwrap();
            assert!(n > 0);
            seen.extend_from_slice(&buf[..n]);
        }
        let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                        transfer-encoding: chunked\r\nconnection: close\r\n\r\n";
        stream.write_all(head.as_bytes()).unwrap();
        for part in [&body.as_bytes()[..cut], &body.as_bytes()[cut..], b""] {
            write!(stream, "{:x}\r\n", part.len()).unwrap();
            stream.write_all(part).unwrap();
            stream.write_all(b"\r\n").unwrap();
            stream.flush().unwrap();
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    let config: McpServerConfig = toml::from_str(&format!(
        "name = \"s\"\ntransport = \"http\"\nurl = \"{url}\""
    ))
    .unwrap();
    let transport = HttpTransport::new(&config).unwrap();
    let got = transport
        .request(7, &serde_json::json!({}), Duration::from_secs(10))
        .await;
    assert_eq!(got.unwrap()["text"], "節末");
    server.join().unwrap();
}
