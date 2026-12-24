//! A scripted model behind a local HTTP server that speaks the Responses API.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

#[allow(dead_code)] // not every test uses all of it
#[derive(Clone, Debug)]
pub struct Request {
    /// `check`, `cold_start`, `wake`, `plan`, or `chat`.
    pub kind: String,
    pub path: String,
    pub authorization: String,
    pub body: Value,
    /// The text of the one input message.
    pub content: String,
}

#[allow(dead_code)]
impl Request {
    /// The JSON object at the end of the message: the context that Samantha sent.
    pub fn context(&self) -> Value {
        let starts = self.content.match_indices('{').map(|(index, _)| index);
        starts
            .filter_map(|start| serde_json::from_str(&self.content[start..]).ok())
            .next()
            .unwrap_or_default()
    }
}

#[allow(dead_code)]
pub enum Reply {
    Json(Value),
    Text(String),
    /// Status and body.
    Error(u16, String),
}

pub struct Model {
    pub url: String,
    requests: Arc<Mutex<Vec<Request>>>,
}

#[allow(dead_code)]
impl Model {
    pub fn start(script: impl Fn(&Request) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a local port");
        let url = format!("http://{}", listener.local_addr().expect("an address"));
        let requests: Arc<Mutex<Vec<Request>>> = Arc::default();
        let (seen, script) = (requests.clone(), Arc::new(script));
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (seen, script) = (seen.clone(), script.clone());
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream);
                    while let Some(request) = read(&mut reader) {
                        seen.lock().unwrap().push(request.clone());
                        answer(reader.get_mut(), script(&request));
                    }
                });
            }
        });
        Self { url, requests }
    }

    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }

    pub fn requests_of(&self, kind: &str) -> Vec<Request> {
        let mut found = self.requests();
        found.retain(|request| request.kind == kind);
        found
    }
}

fn read(reader: &mut BufReader<TcpStream>) -> Option<Request> {
    let mut line = String::new();
    if reader.read_line(&mut line).ok()? == 0 {
        return None;
    }
    let path = line.split_whitespace().nth(1)?.to_string();
    let (mut length, mut authorization) = (0, String::new());
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).ok()?;
        let Some((name, value)) = header.trim_end().split_once(": ") else {
            break;
        };
        match name.to_lowercase().as_str() {
            "content-length" => length = value.parse().ok()?,
            "authorization" => authorization = value.to_string(),
            _ => {}
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
    let kind = match body["text"]["format"]["name"].as_str() {
        _ if path.starts_with("/v1/models/") => "check",
        Some("samantha_cold_start_analysis") => "cold_start",
        Some("samantha_wake") => "wake",
        Some("samantha_runtime_plan") => "plan",
        _ => "chat",
    };
    Some(Request {
        kind: kind.into(),
        path,
        authorization,
        content: body["input"][0]["content"]
            .as_str()
            .unwrap_or_default()
            .into(),
        body,
    })
}

fn answer(stream: &mut TcpStream, reply: Reply) {
    let output = |text: String| {
        json!({"status": "completed", "output": [
            {"type": "reasoning", "summary": []},
            {"type": "message", "content": [{"type": "output_text", "text": text}]},
        ]})
        .to_string()
    };
    let (status, body) = match reply {
        Reply::Json(value) => (200, output(value.to_string())),
        Reply::Text(text) => (200, output(text)),
        Reply::Error(status, body) => (status, body),
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
}
