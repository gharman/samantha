//! Deterministic watchers over the program's output.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::metrics::{number, MetricStore};
use crate::util::now;

#[derive(Clone, Debug)]
pub(crate) struct WakeEvent {
    pub sentinel: &'static str,
    pub evidence: Value,
    pub at: f64,
}

impl WakeEvent {
    pub(crate) fn new(sentinel: &'static str, evidence: Value) -> Self {
        Self {
            sentinel,
            evidence,
            at: now(),
        }
    }

    /// Events that end an until_failure intervention.
    pub(crate) fn is_failure(&self) -> bool {
        static FAILURE: OnceLock<Regex> = OnceLock::new();
        let line = self.evidence["line"].as_str().unwrap_or_default();
        self.sentinel == "nan-inf"
            || (self.sentinel == "log-novelty"
                && FAILURE
                    .get_or_init(|| {
                        Regex::new(r"\b(ERROR|CRITICAL|panicked)\b").expect("valid pattern")
                    })
                    .is_match(line))
    }
}

#[derive(Default)]
pub(crate) struct Sentinels {
    templates: HashSet<String>,
    /// Sentinel and series: when it last fired. Each fires once, unless it re-arms.
    fired: HashMap<String, f64>,
    /// Seconds after which an unmet target fires again.
    gap_rearm: Option<f64>,
}

impl Sentinels {
    pub(crate) fn new(gap_rearm: Option<f64>) -> Self {
        Self {
            gap_rearm,
            ..Self::default()
        }
    }

    pub(crate) fn inspect_line(&mut self, text: &str) -> Vec<WakeEvent> {
        static NOTABLE: OnceLock<Regex> = OnceLock::new();
        static VARIABLE: OnceLock<Regex> = OnceLock::new();
        // Rust programs say WARN, and a panic has no ERROR in its line.
        let notable = NOTABLE.get_or_init(|| {
            Regex::new(r"(?i)\b(?:ERROR|WARN(?:ING)?|panicked)\b").expect("valid pattern")
        });
        if !notable.is_match(text) {
            return Vec::new();
        }
        let template = VARIABLE
            .get_or_init(|| Regex::new(r"(?:0x)?[0-9a-f]{4,}|\d+").expect("valid pattern"))
            .replace_all(&text.to_lowercase(), "#")
            .into_owned();
        if !self.templates.insert(template.clone()) {
            return Vec::new();
        }
        let evidence = json!({"line": text, "template": template});
        self.once(vec![WakeEvent::new("log-novelty", evidence)])
    }

    pub(crate) fn inspect_metrics(&mut self, metrics: &MetricStore) -> Vec<WakeEvent> {
        let mut events = Vec::new();
        for (name, values) in &metrics.series {
            // Series hold up to 4,096 points; look at the tail only.
            let skipped = values.len().saturating_sub(25);
            let window: Vec<f64> = values.iter().skip(skipped).copied().collect();
            let (Some(first), Some(last)) = (window.first(), window.last()) else {
                continue;
            };
            let numbers = |values: &[f64]| values.iter().copied().map(number).collect::<Value>();
            if window.iter().any(|value| !value.is_finite()) {
                let tail = &window[window.len().saturating_sub(3)..];
                events.push(WakeEvent::new(
                    "nan-inf",
                    json!({"series": name, "values": numbers(tail)}),
                ));
            }
            let full = window.len() >= 20;
            let reference = metrics.references.get(name).copied();
            let below = reference.filter(|reference| {
                full && reference - last > 0.05 && (last - first).abs() < 0.005
            });
            if let Some(reference) = below {
                let mut evidence = json!({
                    "series": name, "value": number(*last), "reference": number(reference),
                });
                if let Some(line) = metrics.last_line.get(name) {
                    evidence["line"] = json!(line);
                }
                events.push(WakeEvent::new("gap", evidence));
                // A flat series below its target is one problem: the gap wake covers
                // it, so it does not also cost a stall wake (and a model call).
                continue;
            }
            let high = window.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            let low = window.iter().copied().fold(f64::INFINITY, f64::min);
            if full && high - low < 1e-6 {
                events.push(WakeEvent::new(
                    "stall",
                    json!({"series": name, "window": numbers(&window)}),
                ));
            }
        }
        self.once(events)
    }

    fn once(&mut self, events: Vec<WakeEvent>) -> Vec<WakeEvent> {
        events
            .into_iter()
            .filter(|event| {
                let subject = event.evidence["series"]
                    .as_str()
                    .or(event.evidence["template"].as_str());
                let key = format!("{}{}", event.sentinel, subject.unwrap_or_default());
                let rearm = self.gap_rearm.filter(|_| event.sentinel == "gap");
                let fresh = match self.fired.get(&key) {
                    None => true,
                    Some(last) => rearm.is_some_and(|after| event.at - last >= after),
                };
                if fresh {
                    self.fired.insert(key, event.at);
                }
                fresh
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(events: &[WakeEvent]) -> Vec<&'static str> {
        events.iter().map(|event| event.sentinel).collect()
    }

    fn store(line: &str, count: usize) -> MetricStore {
        let mut store = MetricStore::default();
        for _ in 0..count {
            store.ingest(line);
        }
        store
    }

    #[test]
    fn a_new_kind_of_warning_fires_once() {
        let mut sentinels = Sentinels::default();
        let events = sentinels.inspect_line("2026-01-02 ERROR worker 17 lost 0xdeadbeef");
        assert_eq!(names(&events), ["log-novelty"]);
        assert!(events[0].is_failure());
        assert!(sentinels
            .inspect_line("2026-01-03 ERROR worker 9 lost 0xcafebabe")
            .is_empty());
        let events = sentinels.inspect_line("WARN app: slow");
        assert_eq!(names(&events), ["log-novelty"]);
        assert!(!events[0].is_failure());
        let events = sentinels.inspect_line("thread 'main' (7) panicked at src/main.rs:3:5:");
        assert!(events[0].is_failure());
        assert!(sentinels
            .inspect_line("INFO terror averted, no warnings")
            .is_empty());
    }

    #[test]
    fn non_finite_values_fire_and_the_word_info_does_not() {
        let mut sentinels = Sentinels::default();
        let events = sentinels.inspect_metrics(&store("loss: NaN", 1));
        assert_eq!(names(&events), ["nan-inf"]);
        assert_eq!(events[0].evidence["values"], json!(["NaN"]));
        assert!(events[0].is_failure());
        let mut sentinels = Sentinels::default();
        assert!(sentinels
            .inspect_metrics(&store("level: info", 30))
            .is_empty());
    }

    #[test]
    fn a_gap_fires_once_and_covers_the_stall() {
        let mut sentinels = Sentinels::default();
        let line = "fidelity/rare: 0.53  (target 0.95)";
        assert!(sentinels.inspect_metrics(&store(line, 19)).is_empty());
        let events = sentinels.inspect_metrics(&store(line, 20));
        assert_eq!(names(&events), ["gap"]);
        assert_eq!(
            events[0].evidence,
            json!({"series": "fidelity.rare", "value": 0.53, "reference": 0.95, "line": line})
        );
        assert!(sentinels.inspect_metrics(&store(line, 25)).is_empty());
        let events = sentinels.inspect_metrics(&store("queue: 4", 20));
        assert_eq!(names(&events), ["stall"]);
        assert!(sentinels
            .inspect_metrics(&store("fidelity/rare: 0.93 (target 0.95)", 25))
            .iter()
            .all(|event| event.sentinel == "stall"));
    }

    #[test]
    fn a_rearmed_gap_fires_again_after_the_dwell() {
        let mut sentinels = Sentinels::new(Some(30.0));
        let metrics = store("fidelity/rare: 0.53 (target 0.95)", 25);
        assert_eq!(sentinels.inspect_metrics(&metrics).len(), 1);
        assert_eq!(sentinels.inspect_metrics(&metrics).len(), 0);
        for at in sentinels.fired.values_mut() {
            *at -= 31.0;
        }
        assert_eq!(names(&sentinels.inspect_metrics(&metrics)), ["gap"]);
    }
}
