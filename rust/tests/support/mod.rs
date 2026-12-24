//! Runs the test host with a scripted model.

pub mod model;

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;

pub const CLIENT: &str = env!("CARGO_BIN_EXE_samantha");

/// Build the test host in the profile and for the target of this test.
pub fn host() -> &'static Path {
    static HOST: OnceLock<PathBuf> = OnceLock::new();
    HOST.get_or_init(|| {
        let folder = Path::new(CLIENT).parent().unwrap();
        let mut target = folder.parent().unwrap();
        let mut build = Command::new(std::env::var("CARGO").unwrap_or("cargo".into()));
        build.args(["build", "-q", "-p", "samantha-host-program"]);
        if folder.ends_with("release") {
            build.arg("--release");
        }
        let triple = target.file_name().unwrap().to_str().unwrap();
        if triple.matches('-').count() >= 2 {
            build.args(["--target", triple]);
            target = target.parent().unwrap();
        }
        build.arg("--target-dir").arg(target);
        build.current_dir(env!("CARGO_MANIFEST_DIR"));
        assert!(
            build.status().expect("cargo runs").success(),
            "the test host builds"
        );
        folder.join("samantha-host-program")
    })
}

pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let number = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Short, because the path of a socket has a limit.
        let path = std::env::temp_dir().join(format!("sam-{}-{number}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A running program with Samantha in it. Its output is collected on threads.
pub struct Host {
    pub dir: TempDir,
    child: Child,
    input: Option<ChildStdin>,
    output: Arc<Mutex<Vec<String>>>,
    errors: Arc<Mutex<Vec<String>>>,
}

impl Host {
    pub fn start(settings: &[(&str, &str)]) -> Self {
        Self::start_program(host(), settings)
    }

    pub fn start_program(program: &Path, settings: &[(&str, &str)]) -> Self {
        let dir = TempDir::new();
        let mut command = Command::new(program);
        isolate(&mut command, &dir.0);
        command
            .envs(settings.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("the host starts");
        Self {
            input: child.stdin.take(),
            output: collect(child.stdout.take().unwrap()),
            errors: collect(child.stderr.take().unwrap()),
            child,
            dir,
        }
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn send(&mut self, command: &str) {
        writeln!(self.input.as_mut().unwrap(), "{command}").unwrap();
    }

    /// What the program printed.
    pub fn output(&self) -> Vec<String> {
        self.output.lock().unwrap().clone()
    }

    /// What Samantha printed, together with the program's stderr.
    pub fn errors(&self) -> Vec<String> {
        self.errors.lock().unwrap().clone()
    }

    /// Wait for a line with this text on stdout or stderr.
    pub fn wait_for(&self, text: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let mut lines = self.errors();
            lines.extend(self.output());
            if let Some(line) = lines.iter().find(|line| line.contains(text)) {
                return line.clone();
            }
            assert!(
                Instant::now() < deadline,
                "no {text:?} in:\n{}",
                lines.join("\n")
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Close the input, wait for the end, and return the exit code.
    pub fn finish(&mut self) -> Option<i32> {
        self.input = None;
        let status = self.child.wait().unwrap();
        std::thread::sleep(Duration::from_millis(50)); // the collectors read the rest
        status.code()
    }

    pub fn socket(&self) -> PathBuf {
        self.dir
            .0
            .join("samantha")
            .join(format!("{}.sock", self.pid()))
    }

    /// The rows of the journal.
    pub fn journal(&self) -> Vec<Value> {
        let state = self.dir.0.join("state");
        let project = std::fs::read_dir(state)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let mut files = std::fs::read_dir(project)
            .unwrap()
            .flatten()
            .map(|file| file.path());
        let journal = files
            .find(|path| path.extension().is_some_and(|name| name == "jsonl"))
            .expect("a journal");
        let text = std::fs::read_to_string(journal).unwrap();
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Folders of its own, and no settings from the machine that runs the test.
pub fn isolate(command: &mut Command, dir: &Path) {
    for (name, _) in std::env::vars_os() {
        let name = name.to_string_lossy().into_owned();
        if name.starts_with("SAMANTHA") || name == "OPENAI_API_KEY" {
            command.env_remove(name);
        }
    }
    command
        .current_dir(dir)
        .env("HOME", dir)
        .env("XDG_RUNTIME_DIR", dir)
        .env("SAMANTHA_STATE_DIR", dir.join("state"));
}

fn collect(stream: impl std::io::Read + Send + 'static) -> Arc<Mutex<Vec<String>>> {
    let lines: Arc<Mutex<Vec<String>>> = Arc::default();
    let target = lines.clone();
    std::thread::spawn(move || {
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            target.lock().unwrap().push(line);
        }
    });
    lines
}
