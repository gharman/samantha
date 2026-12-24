//! Numeric series from lines of program output.

use std::collections::{BTreeMap, VecDeque};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::util::clip;

const SERIES_LENGTH: usize = 4_096;
const REFERENCE_WORDS: [&str; 5] = ["ceiling", "target", "expected", "budget", "limit"];

/// Non-finite values need a word boundary after them. Without it `level: info` is
/// inf and `user: nancy` is nan, and each wakes the nan-inf sentinel and ends the
/// until_failure changes. The Python version has no boundary here.
const NUMBER: &str = r"[-+]?(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][-+]?\d+)?|[-+]?(?:infinity|inf|nan)\b";

struct Patterns {
    pair: Regex,
    space: Regex,
    reference: Regex,
}

fn patterns() -> &'static Patterns {
    static PATTERNS: OnceLock<Patterns> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let build = |text: String| Regex::new(&text).expect("valid pattern");
        Patterns {
            pair: build(format!(
                r"(?i)(?P<name>[A-Z][\w./-]*(?:\s+[A-Z][\w.-]*)?)\s*[:=]\s*(?P<value>{NUMBER})\s*(?P<pct>%?)"
            )),
            space: build(format!(
                r"(?i)(?P<name>[A-Z][\w./-]+)\s+(?P<value>{NUMBER})(?P<pct>%?)"
            )),
            reference: build(format!(
                r"(?i)(?:ceiling|target|expected|budget|limit)\s*[:=]?\s*(?P<value>{NUMBER})"
            )),
        }
    })
}

fn in_token(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '.' | '/' | '-')
}

/// (name, value) for each match whose name starts at a token boundary.
fn matches(pattern: &Regex, line: &str) -> Vec<(String, f64)> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(captures) = pattern.captures_at(line, from) {
        let name = captures.name("name").expect("named group");
        if line[..name.start()]
            .chars()
            .next_back()
            .is_some_and(in_token)
        {
            // Inside a token (a hash, base64): go on after the whole token, so that
            // a long one is not scanned again from each of its characters.
            let rest = &line[name.start()..];
            from = name.start() + rest.find(|c| !in_token(c)).unwrap_or(rest.len());
            continue;
        }
        if let Ok(mut value) = captures["value"].parse::<f64>() {
            if !captures["pct"].is_empty() {
                value /= 100.0;
            }
            found.push((series_name(name.as_str()), value));
        }
        from = captures.get(0).expect("whole match").end();
    }
    found
}

fn series_name(raw: &str) -> String {
    static GAPS: OnceLock<Regex> = OnceLock::new();
    GAPS.get_or_init(|| Regex::new(r"[\s/]+").expect("valid pattern"))
        .replace_all(raw.trim(), ".")
        .to_lowercase()
}

#[derive(Default)]
pub(crate) struct MetricStore {
    pub(crate) series: BTreeMap<String, VecDeque<f64>>,
    pub(crate) references: BTreeMap<String, f64>,
    /// The last line that gave each series a value: wakes show it as evidence.
    pub(crate) last_line: BTreeMap<String, String>,
}

impl MetricStore {
    /// Record the metrics of one line; returns them as JSON rows for the journal.
    pub(crate) fn ingest(&mut self, line: &str) -> Vec<Value> {
        let patterns = patterns();
        let mut pairs = matches(&patterns.pair, line);
        if pairs.is_empty() {
            pairs = matches(&patterns.space, line);
        }
        let reference = patterns
            .reference
            .captures(line)
            .and_then(|captures| captures["value"].parse::<f64>().ok());
        let mut found = Vec::new();
        for (name, value) in pairs {
            if REFERENCE_WORDS.contains(&name.as_str()) {
                continue;
            }
            crate::state::push_bounded(
                self.series.entry(name.clone()).or_default(),
                value,
                SERIES_LENGTH,
            );
            self.last_line
                .insert(name.clone(), clip(line, 300).to_string());
            let mut item = json!({"series": name, "value": number(value)});
            if let Some(reference) = reference {
                item["reference"] = number(reference);
                self.references.insert(name, reference);
            }
            found.push(item);
        }
        found
    }
}

/// JSON has no NaN or infinity: those become text.
pub(crate) fn number(value: f64) -> Value {
    if value.is_finite() {
        json!(value)
    } else {
        json!(value.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn series(line: &str) -> Vec<(String, f64)> {
        let mut store = MetricStore::default();
        store.ingest(line);
        store
            .series
            .into_iter()
            .map(|(name, values)| (name, values[0]))
            .collect()
    }

    #[test]
    fn pairs_percentages_and_references() {
        let mut store = MetricStore::default();
        let found = store.ingest("round 003  fidelity/rare: 0.53  gpu/util: 72%  (target 0.95)");
        assert_eq!(
            Value::from(found),
            json!([
                {"series": "fidelity.rare", "value": 0.53, "reference": 0.95},
                {"series": "gpu.util", "value": 0.72, "reference": 0.95},
            ])
        );
        assert_eq!(store.references["fidelity.rare"], 0.95);
        assert!(store.last_line["fidelity.rare"].starts_with("round 003"));
        assert_eq!(series("loss=3.1e-2"), [("loss".into(), 0.031)]);
        assert_eq!(series("step 40"), [("step".into(), 40.0)]);
        assert_eq!(series("target: 0.95"), []);
    }

    #[test]
    fn non_finite_values_are_read() {
        for (line, sign) in [
            ("loss: inf", 1.0),
            ("loss=-inf", -1.0),
            ("loss = Infinity,", 1.0),
            ("loss inf", 1.0),
        ] {
            assert_eq!(
                series(line),
                [("loss".into(), sign * f64::INFINITY)],
                "{line}"
            );
        }
        for line in ["loss: NaN", "loss=nan, step=1", "loss nan"] {
            assert!(
                series(line)
                    .iter()
                    .any(|(name, v)| name == "loss" && v.is_nan()),
                "{line}"
            );
        }
    }

    #[test]
    fn words_that_start_like_a_non_finite_value_are_not_numbers() {
        for line in [
            "level: info",
            "level=INFO",
            "log level info",
            "user: nancy",
            "user nancy",
            "mode = inference",
            "size: nano",
            "state: infinitely",
            "target: info",
        ] {
            let mut store = MetricStore::default();
            assert!(store.ingest(line).is_empty(), "{line}");
            assert!(
                store.series.is_empty() && store.references.is_empty(),
                "{line}"
            );
        }
        // A name can have two words, as in the Python version.
        assert_eq!(series("level: info loss: 0.5"), [("info.loss".into(), 0.5)]);
    }

    #[test]
    fn long_tokens_are_scanned_once() {
        let line = format!("{}: x {}=", "a1".repeat(100_000), "b/".repeat(100_000));
        let started = std::time::Instant::now();
        assert!(series(&line).is_empty());
        assert!(started.elapsed().as_secs() < 2, "{:?}", started.elapsed());
        assert_eq!(series("9loss: 1"), [], "a name starts at a token boundary");
    }
}
