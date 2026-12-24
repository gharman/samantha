//! The `samantha` command: attach a terminal to a resident in a running process.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::chat::{pid_of, remove, runtime_dir};
use crate::config::Config;
use crate::llm::Llm;
use crate::state::{push_bounded, read_text, state_root, Journal};
use crate::util::{clip, now};

const USAGE: &str = "usage: samantha [-h] [--pid PID] [--list]";
const HELP: &str = "
Attach a terminal to a Samantha resident in a running process.

options:
  -h, --help  show this help message and exit
  --pid PID   connect to this process
  --list      list running Samantha residents
  --version   show the version and exit";

/// Run the client and return its exit code.
pub fn main() -> i32 {
    let mut pid = None;
    let mut list = false;
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}\n{HELP}");
                return 0;
            }
            "--version" => {
                println!("samantha {}", env!("CARGO_PKG_VERSION"));
                return 0;
            }
            "--list" => list = true,
            _ => {
                let value = match argument.strip_prefix("--pid") {
                    Some("") => arguments.next(),
                    Some(rest) => rest.strip_prefix('=').map(String::from),
                    None => return fail(&format!("unrecognized arguments: {argument}")),
                };
                match value.as_deref().map(str::parse::<u32>) {
                    Some(Ok(value)) => pid = Some(value),
                    _ => return fail("argument --pid: expected a process id"),
                }
            }
        }
    }
    let found = residents();
    if list {
        for (pid, _) in found {
            println!("{pid}");
        }
        return 0;
    }
    let chosen = match pid {
        Some(pid) => Some(runtime_dir().join(format!("{pid}.sock"))).filter(|path| path.exists()),
        None if found.len() == 1 => Some(found[0].1.clone()),
        None => None,
    };
    match chosen {
        Some(path) => connect(&path),
        None if pid.is_none() && found.len() > 1 => {
            fail("multiple residents are running; choose one with --pid")
        }
        None => fail("no running Samantha resident found"),
    }
}

fn fail(problem: &str) -> i32 {
    eprintln!("{USAGE}\nsamantha: error: {problem}");
    2
}

fn residents() -> Vec<(u32, PathBuf)> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(runtime_dir())
        .into_iter()
        .flatten()
        .flatten()
    {
        let path = entry.path();
        let Some(pid) = pid_of(&path) else { continue };
        if is_alive(pid) {
            found.push((pid, path));
        } else {
            remove(&path); // left by a process that was killed
        }
    }
    found.sort();
    found
}

fn is_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 sends nothing.
    let result = unsafe { libc::kill(pid, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// One line from the terminal. None at the end of the input or for an empty line.
fn ask(prompt: &str) -> Option<String> {
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).ok()?;
    let line = line.trim_end_matches(['\r', '\n']).to_string();
    (!line.is_empty()).then_some(line)
}

fn ends(line: &str) -> bool {
    matches!(line.trim(), "bye" | "quit" | "exit")
}

fn text(message: &Value, name: &str, default: &str) -> String {
    match &message[name] {
        Value::Null => default.into(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn connect(path: &Path) -> i32 {
    let Ok(mut client) = UnixStream::connect(path) else {
        // The id of a dead process can belong to a new one that has no resident.
        remove(path);
        let pid = path.file_stem().unwrap_or_default().to_string_lossy();
        println!("Samantha in process {pid} is no longer running.");
        return 1;
    };
    let Ok(incoming) = client.try_clone() else {
        return 1;
    };
    let mut incoming = BufReader::new(incoming);
    let mut receive =
        || -> Option<Value> {
            let mut line = Vec::new();
            match incoming.read_until(b'\n', &mut line) {
                Ok(count) if count > 0 => Some(serde_json::from_slice(&line).unwrap_or_else(
                    |_| json!({"error": "The resident sent an unreadable response."}),
                )),
                _ => None,
            }
        };
    let hello = receive().unwrap_or_default();
    println!(
        "Connected to Samantha in process {}",
        text(&hello, "pid", "unknown")
    );
    println!(
        "Project: {} ({})",
        text(&hello, "root", "unknown"),
        text(&hello, "project", "unknown")
    );
    println!(
        "Mode: {} · Model: {}\n",
        text(&hello, "mode", "unknown"),
        text(&hello, "model", "unknown")
    );
    while let Some(line) = ask("samantha> ") {
        let kind = if ends(&line) { "bye" } else { "command" };
        let message = json!({"type": kind, "text": line});
        if client.write_all(format!("{message}\n").as_bytes()).is_err() {
            return continue_detached(&hello, line, false);
        }
        println!("Samantha is working…");
        let Some(response) = receive() else {
            return continue_detached(&hello, line, true);
        };
        for notice in response["notices"].as_array().into_iter().flatten() {
            println!("⚑ {}", notice.as_str().unwrap_or_default());
        }
        let reply = ["reply", "error"]
            .iter()
            .find_map(|name| response[*name].as_str().filter(|text| !text.is_empty()));
        println!("{}\n", reply.unwrap_or("No response."));
        if kind == "bye" {
            break;
        }
    }
    0
}

/// Continue the conversation from the state on disk after the process ended.
fn continue_detached(hello: &Value, pending: String, delivered: bool) -> i32 {
    println!(
        "\nThe host process {} is no longer active.",
        text(hello, "pid", "unknown")
    );
    println!("Continuing in detached chat mode; live inspection and actions are unavailable.\n");
    let delivery = if delivered {
        "The last message was sent, but the process ended before returning a response; its \
         effects are unknown and must not be claimed."
    } else {
        "The last message was not delivered to the resident process."
    };
    let root = PathBuf::from(text(hello, "root", "."));
    let config = Config::load(&root);
    let Some(key) = &config.api_key else {
        println!("Detached chat is unavailable because no model credentials were found.");
        return 0;
    };
    let model = text(hello, "model", &config.model);
    let llm = Llm::new(key, &model, &config.base_url, config.llm_timeout);
    let project = text(hello, "project", "unknown");
    let state = match state_root(&project, config.state_dir.as_deref()) {
        Ok(state) => state,
        Err(error) => {
            println!("Detached chat could not start: {error}");
            return 0;
        }
    };
    let run = format!("detached-{}-{}", now() as u64, std::process::id());
    let journal = Journal::new(&state, Some(run));
    let theory = match clip(&read_text(&state.join("model.md")), 30_000) {
        "" => "No persisted project theory is available.".to_string(),
        theory => theory.to_string(),
    };
    let mut history = detached_history(&state, 40);
    let mut line = Some(pending);
    while let Some(message) = line.filter(|line| !ends(line)) {
        println!("Samantha is working…");
        let content = format!(
            "The observed Rust process has ended. Continue Samantha's conversation using \
             persisted project memory, but do not claim live inspection, runtime state, or \
             actions. {delivery} If this message requested an action, discuss what could be \
             done after a new resident starts.\n\n\
             Project root: {}\nPersisted theory:\n{theory}\n\n\
             Recent conversation:\n{}\n\nOperator: {message}",
            root.display(),
            json!(history),
        );
        match llm.chat(&content) {
            Err(error) => println!("Detached model request failed: {error}\n"),
            Ok(reply) => {
                println!("{reply}\n");
                for (direction, text) in [("in", &message), ("out", &reply)] {
                    let row = json!({"direction": direction, "text": text});
                    push_bounded(&mut history, row.clone(), 40);
                    let mut row = row;
                    row["detached"] = json!(true);
                    journal.write("chat", row);
                }
            }
        }
        line = ask("samantha (detached)> ");
    }
    0
}

/// The last chat rows of the newest five journals.
fn detached_history(state: &Path, limit: usize) -> VecDeque<Value> {
    let mut journals: Vec<PathBuf> = std::fs::read_dir(state)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            name.starts_with("journal-") && name.ends_with(".jsonl")
        })
        .collect();
    journals.sort();
    let mut rows = VecDeque::new();
    for path in &journals[journals.len().saturating_sub(5)..] {
        for line in read_text(path).lines() {
            let row: Value = serde_json::from_str(line).unwrap_or_default();
            if row["type"] == "chat" {
                let row = json!({"direction": row["direction"], "text": row["text"]});
                push_bounded(&mut rows, row, limit);
            }
        }
    }
    rows
}
