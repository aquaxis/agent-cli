//! A model for stage 2: a server on this machine that speaks the ollama protocol
//! and has `bash` run one command.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use serde_json::{json, Value};
use toml::Table;

pub struct Model {
    url: String,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl Model {
    pub fn start() -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").context("cannot start the stand-in")?;
        let url = format!("http://{}", listener.local_addr()?);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        // Ends with the process.
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                // A broken connection is the program's to report.
                let _ = answer(stream, &seen);
            }
        });
        Ok(Self { url, requests })
    }

    /// The `[provider]` that leads here.
    pub fn provider(&self) -> Table {
        let mut entry = Table::new();
        entry.insert("model".into(), "selftest".into());
        entry.insert("base_url".into(), self.url.clone().into());
        let mut provider = Table::new();
        provider.insert("kind".into(), "ollama".into());
        provider.insert("ollama".into(), entry.into());
        provider
    }

    /// Whether the program had a tool `bash` for the model.
    pub fn offered_bash(&self) -> bool {
        let requests = self.requests.lock().unwrap();
        let mut tools = requests.iter().filter_map(|r| r["tools"].as_array());
        tools.any(|tools| tools.iter().any(|t| t["function"]["name"] == "bash"))
    }

    /// What the program told the model as the result of its tool call.
    pub fn tool_output(&self) -> Option<String> {
        let requests = self.requests.lock().unwrap();
        requests.iter().find_map(tool_result).map(String::from)
    }
}

fn tool_result(request: &Value) -> Option<&str> {
    let messages = request["messages"].as_array()?;
    let result = messages.iter().find(|m| m["role"] == "tool")?;
    result["content"].as_str()
}

fn answer(mut stream: TcpStream, seen: &Mutex<Vec<Value>>) -> Result<()> {
    let request = read_request(&stream)?;
    let message = match tool_result(&request) {
        Some(_) => json!({ "content": "done" }),
        None => json!({ "content": "", "tool_calls": [{
            "id": "c1",
            "function": { "name": "bash", "arguments": { "command": "echo selftest" } },
        }]}),
    };
    seen.lock().unwrap().push(request);
    let line = json!({ "message": message, "done": true, "done_reason": "stop" });
    let head = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n";
    stream.write_all(format!("{head}{line}\n").as_bytes())?;
    Ok(())
}

fn read_request(stream: &TcpStream) -> Result<Value> {
    let mut reader = BufReader::new(stream);
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        if line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse()?;
            }
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    Ok(serde_json::from_slice(&body)?)
}
