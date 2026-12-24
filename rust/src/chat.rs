//! The Unix socket for the `samantha` client: one JSON object per line.
//!
//! The protocol and the paths are the same as in the Python version, so either client
//! can attach to either kind of program.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::config::Mode;
use crate::log;
use crate::resident::Resident;
use crate::state::set_mode;
use crate::util::{guarded, lock};

const KINDS: [&str; 9] = [
    "hello", "status", "ask", "answer", "flag", "ack", "intent", "command", "bye",
];

/// The folder with a `<pid>.sock` for each running resident.
pub(crate) fn runtime_dir() -> PathBuf {
    // SAFETY: getuid has no preconditions.
    let fallback = PathBuf::from(format!("/tmp/samantha-{}/samantha", unsafe {
        libc::getuid()
    }));
    let configured = std::env::var_os("XDG_RUNTIME_DIR").filter(|path| !path.is_empty());
    let Some(configured) = configured else {
        return fallback;
    };
    let candidate = PathBuf::from(configured).join("samantha");
    // The path of a socket is limited to 104 bytes on macOS.
    if candidate.join("4294967295.sock").as_os_str().len() > 100 {
        return fallback;
    }
    candidate
}

pub(crate) struct ChatServer {
    resident: Arc<Resident>,
    socket: PathBuf,
    /// Several terminals can attach; their requests take turns.
    turn: Mutex<()>,
}

impl ChatServer {
    pub(crate) fn start(resident: Arc<Resident>) -> Result<Arc<Self>, String> {
        let folder = runtime_dir();
        let failed = |error: std::io::Error| error.to_string();
        let mut builder = std::fs::DirBuilder::new();
        builder
            .recursive(true)
            .mode(0o700)
            .create(&folder)
            .map_err(failed)?;
        let mode = folder.metadata().map_err(failed)?.permissions().mode();
        if mode & 0o077 != 0 {
            return Err("unsafe runtime directory permissions".into());
        }
        let pid = std::process::id();
        let socket = folder.join(format!("{pid}.sock"));
        // A crashed process with the same id can have left its socket.
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).map_err(failed)?;
        set_mode(&socket, 0o600).map_err(failed)?;
        let row = json!({"pid": pid, "project": resident.key});
        std::fs::write(folder.join(format!("{pid}.pid")), row.to_string()).map_err(failed)?;
        let server = Arc::new(Self {
            resident,
            socket,
            turn: Mutex::new(()),
        });
        let accepting = server.clone();
        std::thread::Builder::new()
            .name("samantha-sock".into())
            .spawn(move || accepting.serve(listener))
            .map_err(failed)?;
        Ok(server)
    }

    fn serve(self: Arc<Self>, listener: UnixListener) {
        for client in listener.incoming() {
            let client = match client {
                Ok(client) => client,
                Err(error) => {
                    log::warning(format!("chat disabled: {error}"));
                    return;
                }
            };
            let server = self.clone();
            let session = std::thread::Builder::new().name("samantha-chat-client".into());
            let spawned = session.spawn(move || {
                // One operator's failure or disconnect must not end the chat for others.
                if let Err(error) = guarded(|| server.session(client)) {
                    log::warning(format!("chat client failed: {error}"));
                }
            });
            if let Err(error) = spawned {
                log::warning(format!("chat client failed: {error}"));
            }
        }
    }

    fn session(&self, mut client: UnixStream) -> std::io::Result<()> {
        let resident = &self.resident;
        let mode = resident.config.mode.as_str();
        send(
            &mut client,
            json!({
                "type": "hello", "mode": mode, "project": resident.key,
                "pid": std::process::id(), "root": resident.root.display().to_string(),
                "model": resident.config.model,
            }),
        )?;
        let mut reader = BufReader::new(client.try_clone()?);
        let mut line = Vec::new();
        loop {
            line.clear();
            if reader.read_until(b'\n', &mut line)? == 0 {
                return Ok(());
            }
            let Ok(message) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            let kind = message["type"].as_str().unwrap_or_default().to_string();
            if !KINDS.contains(&kind.as_str()) {
                continue;
            }
            resident.journal.chat("in", &message.to_string());
            let answer = {
                let _turn = lock(&self.turn);
                guarded(|| self.handle(&message)).unwrap_or_else(Err)
            };
            let mut response = answer.unwrap_or_else(|error| {
                log::warning(format!("chat request failed: {error}"));
                json!({"ok": false, "error": format!("Samantha could not answer: {error}")})
            });
            response["mode"] = json!(mode);
            resident.journal.chat("out", &response.to_string());
            response["type"] = json!("status");
            send(&mut client, response)?;
            if kind == "bye" {
                return Ok(());
            }
        }
    }

    fn handle(&self, message: &Value) -> Result<Value, String> {
        let text = message["text"].as_str().unwrap_or_default();
        let resident = &self.resident;
        let reply = |text: String| Ok(json!({"ok": true, "reply": text}));
        // An explicit command, so that "goal of this app?" reaches the model.
        if let Some(goal) = command(text, "/goal") {
            if goal.is_empty() {
                let current = resident.goal().unwrap_or_else(|| "not set".into());
                return reply(format!("Current goal: {current}"));
            }
            resident.set_goal(goal);
            if message["persist"].as_bool() == Some(true) {
                let path = resident.state.join("goals.md");
                let mut file = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .map_err(|error| error.to_string())?;
                writeln!(file, "{goal}").map_err(|error| error.to_string())?;
            }
            return reply(format!("Goal updated: {goal}"));
        }
        if let Some(target) = command(text, "/resolve") {
            return reply(self.resolve(target));
        }
        if let Some(cognition) = resident.cognition().filter(|_| !text.is_empty()) {
            let answer = cognition.chat(text)?;
            let notices = cognition.drain_notices();
            return Ok(json!({"ok": true, "reply": answer, "notices": notices}));
        }
        reply(match resident.config.mode {
            Mode::Observe | Mode::Off => format!(
                "Samantha is in {} mode, which has no conversation; set SAMANTHA=advise (or \
                 act) and restart the host.",
                resident.config.mode.as_str()
            ),
            _ => "Cognition is dormant; configure OPENAI_API_KEY in .env.".into(),
        })
    }

    /// `/resolve`, `/resolve <id>`, or `/resolve all`
    fn resolve(&self, target: &str) -> String {
        let flags = self.resident.open_flags();
        let id = |flag: &Value| flag["id"].as_str().unwrap_or_default().to_string();
        if target.is_empty() {
            let lines: Vec<String> = flags
                .iter()
                .map(|flag| {
                    let summary = flag["summary"].as_str().unwrap_or_default();
                    format!("{}: {summary}", id(flag))
                })
                .collect();
            return if lines.is_empty() {
                "No open flags.".into()
            } else {
                lines.join("\n")
            };
        }
        let mut ids: Vec<String> = match target {
            "all" => flags.iter().map(id).collect(),
            ids => ids.split_whitespace().map(String::from).collect(),
        };
        ids.retain(|id| {
            let cognition = self.resident.cognition();
            cognition.is_some_and(|cognition| cognition.resolve_flag(id, "operator"))
        });
        if ids.is_empty() {
            "No such open flag.".into()
        } else {
            format!("Resolved: {}", ids.join(", "))
        }
    }

    /// Remove the files, so that no client sees this process any more.
    pub(crate) fn stop(&self) {
        remove(&self.socket);
    }
}

/// Remove a socket and the `.pid` file beside it.
pub(crate) fn remove(socket: &Path) {
    for path in [socket.to_path_buf(), socket.with_extension("pid")] {
        let _ = std::fs::remove_file(path);
    }
}

/// The process id in a socket's name.
pub(crate) fn pid_of(socket: &Path) -> Option<u32> {
    let is_socket = socket
        .extension()
        .is_some_and(|name| name.as_bytes() == b"sock");
    let stem = socket.file_stem()?.to_str()?;
    stem.parse().ok().filter(|_| is_socket)
}

fn command<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let rest = text.strip_prefix(name)?;
    (rest.is_empty() || rest.starts_with(' ')).then(|| rest.trim())
}

fn send(client: &mut UnixStream, message: Value) -> std::io::Result<()> {
    client.write_all(format!("{message}\n").as_bytes())
}
