//! Samantha lives inside your Rust program. She reads its source, watches what it
//! prints, talks about it over a local chat, and in act mode changes its live values.
//!
//! ```no_run
//! samantha::start!(); // the first line of main
//! ```
//!
//! The guide is `rust/README.md` in the repository.

#[cfg(not(unix))]
compile_error!("samantha needs Linux or macOS");

mod charter;
mod chat;
#[doc(hidden)]
pub mod client;
mod cognition;
mod config;
mod controller;
mod debuginfo;
mod identity;
mod knobs;
mod live;
mod llm;
mod log;
mod metrics;
mod observer;
mod operator;
mod resident;
mod sentinels;
mod source;
mod state;
mod tap;
#[cfg(test)]
mod testing;
#[cfg(test)]
mod turn_tests;
mod util;
mod value;

use serde_json::json;

pub use knobs::{Args, Bounds, Knob};
pub use log::Message;
pub use serde_json::Value;
pub use value::{KnobValue, Scalar};

use knobs::{Action, Exposure};
use resident::{current, registry};

/// Start Samantha in this process. Make it the first line of `main`.
///
/// It returns at once, and it never panics: if Samantha cannot start, she prints one
/// line that says why. `SAMANTHA=off` turns her off before she does anything.
#[macro_export]
macro_rules! start {
    () => {
        $crate::__start(env!("CARGO_MANIFEST_DIR"), file!())
    };
}

#[doc(hidden)]
pub fn __start(manifest_dir: &str, file: &str) {
    resident::start(manifest_dir, file);
}

/// Declare a knob: an atomic that Samantha can read, and set in act mode.
///
/// The value now is the starting value of the knob. Values outside the bounds are
/// refused. For other types use [`expose_with`].
///
/// ```
/// use std::sync::atomic::AtomicU32;
/// static BATCH: AtomicU32 = AtomicU32::new(32);
/// samantha::expose("batch", &BATCH, (1, 256));
/// samantha::expose("batch without bounds", &BATCH, ..);
/// ```
pub fn expose<K: Knob>(name: &str, knob: K, bounds: impl Into<Bounds<K::Value>>) {
    declare(Exposure::of(name, knob, bounds.into()));
}

/// Declare a knob with a function that reads it and a function that sets it.
///
/// Samantha calls them on her own threads, only inside a turn, a wake, or a startup.
///
/// ```
/// use std::sync::Mutex;
/// static RATE: Mutex<f64> = Mutex::new(0.1);
/// samantha::expose_with(
///     "rate",
///     || *RATE.lock().unwrap(),
///     |rate| *RATE.lock().unwrap() = rate,
///     0.0..=1.0,
/// );
/// ```
pub fn expose_with<T: KnobValue>(
    name: &str,
    get: impl Fn() -> T + Send + Sync + 'static,
    set: impl Fn(T) + Send + Sync + 'static,
    bounds: impl Into<Bounds<T>>,
) {
    declare(Exposure::new(name, get, set, bounds.into()));
}

fn declare(exposure: Exposure) {
    if let Some(resident) = current() {
        resident.record_knob(&exposure.name, exposure.bounds_json());
    }
    registry().expose(exposure);
}

/// Register a function that Samantha can call in act mode. The description tells the
/// model what it does and which arguments it takes.
///
/// ```
/// samantha::action("save", "Write a snapshot. Argument: path (string).", |args| {
///     let path = args.get(0, "path").and_then(|p| p.as_str()).ok_or("path is missing")?;
///     Ok(format!("wrote {path}").into())
/// });
/// ```
pub fn action(
    name: &str,
    description: &str,
    function: impl Fn(&Args) -> Result<Value, String> + Send + Sync + 'static,
) {
    registry().register(Action {
        name: name.into(),
        description: description.into(),
        function: Box::new(function),
    });
}

/// Tell Samantha what you want this program to achieve.
pub fn goal(text: &str) {
    if let Some(resident) = current() {
        resident.set_goal(text);
        resident.journal.chat("api", text);
    }
}

/// Write an event into Samantha's journal. It is evidence for her next answers.
pub fn event(text: &str) {
    if let Some(resident) = current() {
        let row = json!({"source": "api", "payload": text});
        resident.journal.write("observation", row);
    }
}

/// Pause wakes and the findings from them for some minutes. The chat keeps working.
pub fn silence(minutes: u32) {
    if let Some(resident) = current() {
        resident.silence(f64::from(minutes) * 60.0);
    }
}

/// Get each of Samantha's messages, for example to show them in your own interface.
///
/// The function runs on Samantha's thread. `SAMANTHA_LOG_LEVEL` and `SAMANTHA_QUIET`
/// apply to it too.
pub fn on_message(subscriber: impl Fn(&Message) + Send + Sync + 'static) {
    log::subscribe(std::sync::Arc::new(subscriber));
}
