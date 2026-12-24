//! The observation plane: output lines, their metrics, and the recent activity.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Value};

use crate::metrics::MetricStore;
use crate::state::{push_bounded, tail, Journal};
use crate::util::{clip, guarded, lock};
use crate::{log, tap};

/// Output with no line end is cut into lines of this many bytes.
const LINE_LIMIT: usize = 64 * 1024;

type Listener = Box<dyn Fn(&str) + Send + Sync>;

pub(crate) struct Observer {
    journal: Arc<Journal>,
    pub(crate) metrics: Mutex<MetricStore>,
    recent: Mutex<VecDeque<Value>>,
    pub(crate) on_line: OnceLock<Listener>,
    stopping: AtomicBool,
    drained: AtomicBool,
}

impl Observer {
    pub(crate) fn new(journal: Arc<Journal>) -> Arc<Self> {
        Arc::new(Self {
            journal,
            metrics: Mutex::default(),
            recent: Mutex::default(),
            on_line: OnceLock::new(),
            stopping: AtomicBool::new(false),
            drained: AtomicBool::new(false),
        })
    }

    /// Watch stdout and stderr on a thread of its own.
    pub(crate) fn start(self: &Arc<Self>) -> Result<(), String> {
        tap::arm()?;
        let observer = self.clone();
        std::thread::Builder::new()
            .name("samantha-observe".into())
            .spawn(move || observer.follow())
            .map(drop)
            .map_err(|error| error.to_string())
    }

    fn follow(&self) {
        let mut streams = [Stream::new("stdout"), Stream::new("stderr")];
        let mut buffer = Vec::new();
        let mut warned = false;
        loop {
            // Read the flag first: what was written before stop() is then in the ring.
            let stopping = self.stopping.load(Ordering::SeqCst);
            while let Some(fd) = tap::take(&mut buffer) {
                let stream = &mut streams[usize::from(fd == 2)];
                stream.feed(&buffer, &mut |line| self.observe(stream.source, line));
            }
            let lost = tap::dropped();
            if lost > 0 && !warned {
                warned = true;
                log::warning(format!(
                    "output came faster than Samantha reads it; she missed {lost} bytes \
                     (the program lost nothing)"
                ));
            }
            if stopping {
                self.drained.store(true, Ordering::SeqCst);
                return;
            }
            tap::wait();
        }
    }

    pub(crate) fn observe(&self, source: &str, text: &str) {
        let found = lock(&self.metrics).ingest(text);
        let event = json!({"source": source, "text": clip(text, 2_000), "metrics": found});
        push_bounded(&mut lock(&self.recent), event, 200);
        if !found.is_empty() {
            self.journal.write(
                "observation",
                json!({"source": source, "payload": {"text": text, "metrics": found}}),
            );
        }
        if let Some(listener) = self.on_line.get() {
            if let Err(error) = guarded(|| listener(text)) {
                log::warning(format!("observation failed: {error}"));
            }
        }
    }

    pub(crate) fn recent(&self, limit: usize) -> Vec<Value> {
        tail(&lock(&self.recent), limit)
    }

    /// Read what is left in the ring, then stop. At most one second.
    pub(crate) fn stop(&self) {
        tap::disarm();
        self.stopping.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(1);
        while !self.drained.load(Ordering::SeqCst) && Instant::now() < deadline {
            tap::wake();
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

/// Bytes of one stream to whole lines, without terminal colors.
struct Stream {
    source: &'static str,
    pending: Vec<u8>,
    last_frame: Option<Instant>,
}

impl Stream {
    fn new(source: &'static str) -> Self {
        Self {
            source,
            pending: Vec::new(),
            last_frame: None,
        }
    }

    fn feed(&mut self, bytes: &[u8], emit: &mut dyn FnMut(&str)) {
        self.pending.extend_from_slice(bytes);
        let mut start = 0;
        while let Some(length) = self.pending[start..].iter().position(|b| *b == b'\n') {
            emit(&plain(&self.pending[start..start + length]));
            start += length + 1;
        }
        self.pending.drain(..start);
        // A progress display redraws one line with carriage returns: take one sample
        // per second.
        if let Some(at) = self.pending.iter().rposition(|byte| *byte == b'\r') {
            let due = self
                .last_frame
                .is_none_or(|last| last.elapsed() >= Duration::from_secs(1));
            if due {
                emit(&plain(&self.pending[at + 1..]));
                self.last_frame = Some(Instant::now());
            }
            self.pending.drain(..at);
        }
        if self.pending.len() > LINE_LIMIT {
            emit(&plain(&self.pending));
            self.pending.clear();
        }
    }
}

/// The last frame of a line, without color and cursor codes: many Rust loggers color
/// `name=value`.
fn plain(bytes: &[u8]) -> String {
    static CODES: OnceLock<Regex> = OnceLock::new();
    let text = String::from_utf8_lossy(bytes);
    let text = text.strip_suffix('\r').unwrap_or(&text);
    let text = text.rsplit('\r').next().unwrap_or_default();
    if !text.contains('\x1b') {
        return text.to_string();
    }
    CODES
        .get_or_init(|| Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").expect("valid pattern"))
        .replace_all(text, "")
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    fn lines(parts: &[&[u8]]) -> Vec<String> {
        let mut stream = Stream::new("stdout");
        let mut found = Vec::new();
        for part in parts {
            stream.feed(part, &mut |line| found.push(line.to_string()));
        }
        found
    }

    #[test]
    fn lines_are_joined_and_split() {
        assert_eq!(
            lines(&[b"lo", b"ss: 1\nacc", b": 2\n"]),
            ["loss: 1", "acc: 2"]
        );
        assert_eq!(lines(&[b"no line end"]), [""; 0]);
        assert_eq!(
            lines(&[b"dos\r\n", b"\rstep 1\rstep 2\n"]),
            ["dos", "step 2"]
        );
        assert_eq!(
            lines(&[b"\x1b[32m INFO\x1b[0m app: \x1b[3mloss\x1b[0m\x1b[2m=\x1b[0m0.5\n"]),
            [" INFO app: loss=0.5"]
        );
    }

    #[test]
    fn progress_displays_are_sampled() {
        let frames: Vec<String> = (0..50).map(|i| format!("\rstep {i}")).collect();
        let parts: Vec<&[u8]> = frames.iter().map(|frame| frame.as_bytes()).collect();
        assert_eq!(lines(&parts), ["step 0"]);
        let endless = vec![b'x'; LINE_LIMIT + 1];
        assert_eq!(lines(&[&endless]).len(), 1);
    }

    #[test]
    fn metrics_go_to_the_journal_and_output_is_bounded() {
        let dir = TempDir::new();
        let journal = Arc::new(Journal::new(dir.path(), None));
        let observer = Observer::new(journal.clone());
        observer.observe("stdout", "loss: 0.5");
        observer.observe("stdout", "just text");
        let rows = journal.recent(10);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["source"], "stdout");
        assert_eq!(rows[0]["payload"]["metrics"][0]["series"], "loss");
        for _ in 0..300 {
            observer.observe("stderr", &"y".repeat(3_000));
        }
        assert_eq!(observer.recent(1_000).len(), 200);
        assert_eq!(observer.recent(1)[0]["text"].as_str().unwrap().len(), 2_000);
    }
}
