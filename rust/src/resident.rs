//! The resident: startup, the state that the parts share, and the end of the process.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use regex::Regex;
use serde_json::{json, Value};

use crate::chat::ChatServer;
use crate::cognition::Cognition;
use crate::config::{Config, Mode};
use crate::debuginfo::DebugInfo;
use crate::identity::{discover_project, resolve};
use crate::knobs::Registry;
use crate::live::LiveMap;
use crate::llm::Llm;
use crate::log;
use crate::observer::Observer;
use crate::operator::protected;
use crate::sentinels::Sentinels;
use crate::source::{directive_goal, read_source};
use crate::state::{load_json, read_text, redact_text, save_json, state_root, Journal};
use crate::util::{clip, guarded, lock, now, short_number};

pub(crate) struct Resident {
    pub config: Config,
    pub root: PathBuf,
    pub key: String,
    pub state: PathBuf,
    pub journal: Arc<Journal>,
    pub registry: Arc<Registry>,
    observer: Arc<Observer>,
    goal: Mutex<Option<String>>,
    quiet_until: Mutex<f64>,
    inventory: OnceLock<Arc<Value>>,
    cognition: OnceLock<Arc<Cognition>>,
    chat: OnceLock<Arc<ChatServer>>,
    /// A forked child has a copy of all this and none of the threads.
    pid: u32,
}

static RESIDENT: OnceLock<Arc<Resident>> = OnceLock::new();

/// Knobs and functions can be declared before or after `start!()`.
pub(crate) fn registry() -> &'static Arc<Registry> {
    static REGISTRY: OnceLock<Arc<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(Arc::default)
}

pub(crate) fn current() -> Option<&'static Arc<Resident>> {
    RESIDENT.get()
}

/// Start the resident of this process. Nothing that goes wrong here reaches the program.
pub(crate) fn start(manifest_dir: &str, file: &str) {
    // Before everything else, so that `off` costs nothing and leaves no trace.
    if std::env::var("SAMANTHA").is_ok_and(|mode| mode == "off") || RESIDENT.get().is_some() {
        return;
    }
    let result = guarded(|| arm(Path::new(manifest_dir), Path::new(file)));
    if let Err(error) = result.unwrap_or_else(Err) {
        let quiet = std::env::var("SAMANTHA_QUIET").ok();
        if !crate::config::truthy(quiet.as_deref()) {
            let line = format!("[samantha] disabled: {}\n", redact_text(&error));
            crate::tap::write_unobserved(line.as_bytes());
        }
    }
}

fn arm(manifest_dir: &Path, file: &Path) -> Result<(), String> {
    let entry = entry_file(manifest_dir, file);
    let (root, key) = discover_project(entry.as_deref().unwrap_or(manifest_dir));
    let config = Config::load(&root);
    if config.mode == Mode::Off {
        return Ok(());
    }
    log::set_level(&config.log_level);
    for warning in &config.warnings {
        log::warning(warning);
    }
    let state = state_root(&key, config.state_dir.as_deref())
        .map_err(|error| format!("cannot create the state folder: {error}"))?;
    let resident = Resident::new(config, root, key, state, registry().clone());
    if RESIDENT.set(resident.clone()).is_err() {
        return Ok(()); // another thread was first
    }
    for knob in resident.registry.knobs() {
        resident.record_knob(&knob.name, knob.bounds_json());
    }
    resident.clone().run(manifest_dir, entry.as_deref());
    // SAFETY: the handler is a function with no arguments that does not unwind.
    unsafe { libc::atexit(at_exit) };
    Ok(())
}

extern "C" fn at_exit() {
    let _ = guarded(|| {
        if let Some(resident) = RESIDENT.get() {
            if resident.pid == std::process::id() {
                resident.stop();
            }
        }
    });
}

/// `file!()` is relative to the workspace, which is the package folder or above it.
fn entry_file(manifest_dir: &Path, file: &Path) -> Option<PathBuf> {
    let mut candidates = manifest_dir.ancestors().map(|folder| folder.join(file));
    candidates.find(|path| path.is_file())
}

impl Resident {
    pub(crate) fn new(
        config: Config,
        root: PathBuf,
        key: String,
        state: PathBuf,
        registry: Arc<Registry>,
    ) -> Arc<Self> {
        let journal = Arc::new(Journal::new(&state, None));
        Arc::new(Self {
            goal: Mutex::new(config.goal.clone()),
            config,
            root,
            key,
            state,
            observer: Observer::new(journal.clone()),
            journal,
            registry,
            quiet_until: Mutex::new(0.0),
            inventory: OnceLock::new(),
            cognition: OnceLock::new(),
            chat: OnceLock::new(),
            pid: std::process::id(),
        })
    }

    fn run(self: Arc<Self>, manifest_dir: &Path, entry: Option<&Path>) {
        let config = &self.config;
        let thinks = matches!(config.mode, Mode::Advise | Mode::Act);
        if config.api_key.is_none() && thinks {
            log::info("no API key; cognition dormant");
        }
        let mode = config.mode.as_str();
        log::info(format!(
            "resident armed · mode={mode} · pid={} · project={}",
            self.pid, self.key
        ));
        log::info(format!("memory: {}", self.state.display()));
        self.journal.write(
            "observation",
            json!({"source": "boot", "payload": {"mode": mode, "project": self.key}}),
        );
        let patterns = self.watch_lines();
        let observing = self.observer.start();
        if let Err(error) = &observing {
            log::warning(format!("observer disabled: {error}"));
        }
        let read = match entry {
            Some(entry) => self.take_inventory(entry),
            None => Err("the source is not on this machine".into()),
        };
        if let Err(error) = read {
            log::warning(format!("source inventory disabled: {error}"));
        }
        if observing.is_ok() {
            log::info(
                "watching: stdout/stderr, numeric metrics, new warnings, panics, stalls, \
                 aspiration gaps",
            );
        }
        let key = config.api_key.as_deref().filter(|_| thinks);
        if key.is_some() {
            log::info(format!(
                "cognition: checking OpenAI {} · credentials: {}",
                config.model, config.key_source
            ));
        }
        log::info(format!("attach: samantha --pid {}", self.pid));
        for line in patterns {
            log::info(line);
        }
        if let Some(key) = key {
            let llm = Llm::new(key, &config.model, &config.base_url, config.llm_timeout);
            self.start_cognition(llm);
            self.read_live_map(manifest_dir);
        }
        match ChatServer::start(self.clone()) {
            Ok(server) => drop(self.chat.set(server)),
            Err(error) => log::warning(format!("chat unavailable: {error}")),
        }
    }

    pub(crate) fn start_cognition(self: &Arc<Self>, llm: Llm) -> Arc<Cognition> {
        let cognition = self
            .cognition
            .get_or_init(|| Cognition::new(self.clone(), llm));
        cognition.start();
        cognition.clone()
    }

    /// Send each line of output to the sentinels and to the operator's line patterns.
    /// Returns what to say about the patterns.
    pub(crate) fn watch_lines(self: &Arc<Self>) -> Vec<String> {
        let config = &self.config;
        // An unmet target keeps waking cognition, so that a change that fell short (or a
        // turn that failed) gets another turn after the dwell.
        let rearm = config.autonomous().then_some(config.autonomy_dwell);
        let sentinels = Mutex::new(Sentinels::new(rearm));
        let compile = |text: &Option<String>| text.as_deref().and_then(|p| Regex::new(p).ok());
        let (trigger, slack) = (
            compile(&config.autonomy_trigger),
            compile(&config.autonomy_slack),
        );
        let dwell = short_number(config.trigger_dwell);
        let mut said = Vec::new();
        if let Some(pattern) = &trigger {
            said.push(format!(
                "miss lines: /{pattern}/ · first move planned at startup · then one act turn \
                 per {dwell} s while misses continue"
            ));
        }
        if let Some(pattern) = &slack {
            said.push(format!(
                "slack lines: /{pattern}/ · each can move one declared knob back toward its \
                 starting value (never past it) · same {dwell} s dwell as miss lines"
            ));
        }
        let resident = self.clone();
        let listener = move |text: &str| {
            let cognition = resident.cognition.get();
            // Miss and slack lines go past the wake queue, so that the model call of a
            // wake does not hold them up.
            if let Some(cognition) = cognition {
                if trigger
                    .as_ref()
                    .is_some_and(|pattern| pattern.is_match(text))
                {
                    cognition.on_trigger();
                }
                if slack.as_ref().is_some_and(|pattern| pattern.is_match(text)) {
                    cognition.on_slack();
                }
            }
            let mut sentinels = lock(&sentinels);
            let mut events = sentinels.inspect_line(text);
            events.extend(sentinels.inspect_metrics(&lock(&resident.observer.metrics)));
            for event in events {
                resident.journal.write(
                    "observation",
                    json!({"source": "sentinel", "payload": {
                        "sentinel": event.sentinel, "evidence": event.evidence,
                    }}),
                );
                let Some(cognition) = cognition else { continue };
                if let Some(actuator) = cognition.actuator.as_ref().filter(|_| event.is_failure()) {
                    let reason = format!("{}: {}", event.sentinel, event.evidence);
                    actuator.runtime.on_failure(&reason);
                }
                cognition.submit(event);
            }
        };
        let _ = self.observer.on_line.set(Box::new(listener));
        said
    }

    fn take_inventory(&self, entry: &Path) -> Result<(), String> {
        let inventory = read_source(entry, &self.root);
        self.set_inventory(inventory.clone())
            .map_err(|error| error.to_string())?;
        let entry = inventory["entry"].as_str().unwrap_or_default();
        let info = &inventory["files"][entry];
        let goal = self.config.goal.clone();
        let purpose = goal
            .clone()
            .or_else(|| info["docstring"].as_str().map(String::from))
            .unwrap_or_else(|| format!("Entry point {entry}"));
        let directives = self.directives();
        let model = format!(
            "# Program inventory\n\n\
             - Project root: {}\n\
             - Entry point: {entry}\n\
             - Current purpose: {purpose}\n\
             - Operator goal: {}\n\
             - Daemon directives: {}\n\n\
             ## Entry source\n\n```rust\n{}\n```\n",
            self.root.display(),
            goal.as_deref().unwrap_or("not specified"),
            if directives.is_empty() {
                "none".into()
            } else {
                directives.join("; ")
            },
            clip(info["text"].as_str().unwrap_or_default(), 20_000),
        );
        std::fs::write(self.state.join("model.md"), model).map_err(|error| error.to_string())?;
        let shown = goal
            .or_else(|| directive_goal(&directives).map(|goal| format!("{goal} (// daemon:)")))
            .unwrap_or_else(|| "not specified".into());
        log::info(format!(
            "source: {entry} · files inventoried: {} · goal: {shown} · directives: {}",
            inventory["files"]
                .as_object()
                .map_or(0, |files| files.len()),
            inventory["directives"].as_array().map_or(0, Vec::len),
        ));
        Ok(())
    }

    pub(crate) fn set_inventory(&self, inventory: Value) -> std::io::Result<()> {
        save_json(&self.state.join("source-inventory.json"), &inventory)?;
        let _ = self.inventory.set(Arc::new(inventory));
        // The operator can add standing goals by hand.
        let goals = self.state.join("goals.md");
        let mut open = std::fs::OpenOptions::new();
        open.create(true).append(true).open(goals).map(drop)
    }

    /// Find the project's statics on a thread of its own: this can take a second.
    fn read_live_map(self: &Arc<Self>, manifest_dir: &Path) {
        let Some(cognition) = self.cognition.get().cloned() else {
            return;
        };
        if cognition.actuator.is_none() {
            return;
        }
        // Debug information has the paths as cargo saw them, before links are resolved.
        let as_built = manifest_dir
            .ancestors()
            .find(|folder| resolve(folder) == self.root)
            .unwrap_or(&self.root)
            .to_path_buf();
        let thread = std::thread::Builder::new().name("samantha-map".into());
        let spawned = thread.spawn(move || {
            let Some(actuator) = &cognition.actuator else {
                return;
            };
            let found = guarded(|| DebugInfo::of_this_program(&as_built)).unwrap_or_else(Err);
            match found {
                Ok(info) => {
                    let map = LiveMap::new(info);
                    log::info(format!(
                        "live map: {} static(s) found in the debug information",
                        map.len()
                    ));
                    actuator.runtime.set_map(map);
                }
                Err(reason) => {
                    log::info(format!(
                        "live map: {reason}; only declared knobs can change"
                    ));
                    actuator.runtime.set_map(LiveMap::default());
                }
            }
        });
        if let Err(error) = spawned {
            log::warning(format!("live map disabled: {error}"));
        }
    }

    fn stop(&self) {
        self.observer.stop();
        if let Some(chat) = self.chat.get() {
            chat.stop();
        }
        self.journal.close();
    }

    // --- what the parts share -------------------------------------------------------

    pub(crate) fn cognition(&self) -> Option<&Arc<Cognition>> {
        self.cognition.get()
    }

    pub(crate) fn open_flags(&self) -> Vec<Value> {
        self.cognition
            .get()
            .map(|c| c.open_flags())
            .unwrap_or_default()
    }

    pub(crate) fn inventory(&self) -> Arc<Value> {
        self.inventory.get().cloned().unwrap_or_default()
    }

    /// A line of program output.
    #[cfg(test)]
    pub(crate) fn print(&self, line: &str) {
        self.observer.observe("stdout", line);
    }

    pub(crate) fn recent_activity(&self, limit: usize) -> Vec<Value> {
        self.observer.recent(limit)
    }

    pub(crate) fn goal(&self) -> Option<String> {
        lock(&self.goal).clone()
    }

    pub(crate) fn set_goal(&self, goal: &str) {
        *lock(&self.goal) = Some(goal.to_string());
    }

    pub(crate) fn silence(&self, seconds: f64) {
        *lock(&self.quiet_until) = now() + seconds;
    }

    pub(crate) fn is_quiet(&self) -> bool {
        now() < *lock(&self.quiet_until)
    }

    /// The '// daemon:' directives.
    pub(crate) fn directives(&self) -> Vec<String> {
        let inventory = self.inventory();
        let found = inventory["directives"].as_array().into_iter().flatten();
        found
            .filter_map(Value::as_str)
            .take(20)
            .map(|text| clip(text, 300).to_string())
            .collect()
    }

    /// The current and standing goals, for every model context. With no goal set, a
    /// '// daemon: goal ...' directive is the goal.
    pub(crate) fn operator_intent(&self) -> Value {
        let text = read_text(&self.state.join("goals.md"));
        let lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
        let standing: Vec<&str> = lines.collect();
        json!({
            "current_goal": self.goal().or_else(|| directive_goal(&self.directives())),
            "standing_goals": standing[standing.len().saturating_sub(20)..],
        })
    }

    /// The declared knobs with their values, for a wake.
    pub(crate) fn knob_values(&self, limit: usize) -> Vec<Value> {
        let knobs = self.registry.knobs().into_iter().take(limit);
        knobs
            .map(|knob| {
                let value = match knob.get() {
                    Ok(value) => value.to_json(),
                    Err(error) => json!(format!("unreadable: {error}")),
                };
                json!({
                    "name": knob.name, "value": value, "bounds": knob.bounds_json(),
                    "start": knob.start_json(),
                })
            })
            .collect()
    }

    /// Keep the declaration in ledger.json.
    pub(crate) fn record_knob(&self, name: &str, bounds: Value) {
        static WRITING: Mutex<()> = Mutex::new(());
        let _writing = lock(&WRITING);
        let path = self.state.join("ledger.json");
        let mut ledger = load_json(&path);
        let state = if protected(name).is_some() {
            "protected"
        } else {
            "declared"
        };
        if let Some(rows) = ledger.as_object_mut() {
            rows.insert(name.into(), json!({"state": state, "bounds": bounds}));
            let _ = save_json(&path, &ledger);
        }
    }
}
