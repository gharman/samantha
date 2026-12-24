//! Samantha's own messages: terminal lines, and the host's subscribers.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use crate::tap;
use crate::util::{guarded, lock};

/// One message from Samantha.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Message {
    /// `flag`, `question`, `proposal`, or `acted`; `info` or `warning` for the rest.
    pub kind: String,
    /// The message without its kind.
    pub text: String,
}

type Subscriber = Arc<dyn Fn(&Message) + Send + Sync>;

const INFO: u8 = 20;
const WARNING: u8 = 30;
const OFF: u8 = 100;

static LEVEL: AtomicU8 = AtomicU8::new(INFO);
static SUBSCRIBERS: Mutex<Vec<Subscriber>> = Mutex::new(Vec::new());

/// `INFO`, `WARNING`, `ERROR`, `CRITICAL`, or `OFF`; anything else means `INFO`.
pub(crate) fn set_level(name: &str) {
    let level = match name.to_uppercase().as_str() {
        "OFF" => OFF,
        "CRITICAL" => 50,
        "ERROR" => 40,
        "WARNING" => WARNING,
        _ => INFO,
    };
    LEVEL.store(level, Ordering::Relaxed);
}

pub(crate) fn subscribe(subscriber: Subscriber) {
    lock(&SUBSCRIBERS).push(subscriber);
}

pub(crate) fn info(text: impl AsRef<str>) {
    emit(INFO, "info", text.as_ref());
}

pub(crate) fn warning(text: impl AsRef<str>) {
    emit(WARNING, "warning", text.as_ref());
}

fn emit(level: u8, default_kind: &str, text: &str) {
    if level < LEVEL.load(Ordering::Relaxed) {
        return;
    }
    // Straight to the terminal: the tap must not observe Samantha's own lines.
    tap::write_unobserved(format!("[samantha] {text}\n").as_bytes());
    let subscribers = lock(&SUBSCRIBERS).clone();
    if subscribers.is_empty() {
        return;
    }
    let message = match text.split_once(": ") {
        Some((kind @ ("flag" | "question" | "proposal" | "acted"), rest)) => Message {
            kind: kind.into(),
            text: rest.into(),
        },
        _ => Message {
            kind: default_kind.into(),
            text: text.into(),
        },
    };
    for subscriber in subscribers {
        let _ = guarded(|| subscriber(&message));
    }
}
