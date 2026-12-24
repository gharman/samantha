//! Audited operations on the live program, in groups that can be reverted.

use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Value};

use crate::knobs::{Action, Args, Exposure, Registry};
use crate::live::{LiveMap, Location, LOCKED};
use crate::log;
use crate::state::Journal;
use crate::util::{clip, hex_id, lock, now, repr, short_number};
use crate::value::Scalar;

const DEFAULT_TEMPORARY_S: f64 = 120.0;
/// Places in the live map that one look reads at most.
const MAX_NODES: usize = 4_000;
/// How long the first turn waits for the debug information.
const MAP_WAIT: Duration = Duration::from_secs(20);

/// Keywords must be whole parts of a path: `retrieval` is not `eval`.
const PROTECT: &str = r#"(?i)(?:^|[-_./:"\s])(eval|seed|tests?|ckpt|checkpoint)(?:$|[-_./:"\s])"#;

/// Why a path must not change.
pub(crate) fn protected(path: &str) -> Option<String> {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    let pattern = PATTERN.get_or_init(|| Regex::new(PROTECT).expect("valid pattern"));
    let found = pattern.captures(path)?;
    Some(format!(
        "path is protected (matched {} via /{PROTECT}/)",
        repr(&found[1])
    ))
}

/// One operation of a plan.
#[derive(Clone, Debug, Default)]
pub(crate) struct Operation {
    pub op: String,
    pub path: String,
    pub query: String,
    pub value: Value,
    pub args: Args,
    pub duration_s: Option<f64>,
    /// The model marked the operation as a write (only a `call` depends on it).
    pub writes: bool,
    /// Malformed JSON in the plan. The operation then fails: a default in the place of
    /// the value would look like a verified change.
    pub decode_error: Option<String>,
}

impl Operation {
    pub(crate) fn is_write(&self) -> bool {
        match self.op.as_str() {
            "call" => self.writes,
            op => matches!(op, "set" | "emit" | "revert"),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct OperationResult {
    pub op: String,
    pub path: String,
    pub ok: bool,
    pub detail: String,
    pub verified: bool,
    pub value: Value,
}

impl OperationResult {
    fn failed(op: &str, path: &str, detail: impl Into<String>) -> Self {
        Self {
            op: op.into(),
            path: path.into(),
            ok: false,
            detail: detail.into(),
            verified: false,
            value: Value::Null,
        }
    }

    fn done(op: &str, path: &str, detail: impl Into<String>, value: Value) -> Self {
        Self {
            ok: true,
            verified: true,
            value,
            ..Self::failed(op, path, detail)
        }
    }

    pub(crate) fn to_json(&self) -> Value {
        json!({
            "op": self.op, "path": self.path, "ok": self.ok, "detail": self.detail,
            "verified": self.verified, "value": self.value,
        })
    }
}

/// Something in the live map that an operation can use.
#[derive(Clone)]
enum Target {
    Knob(Arc<Exposure>),
    Action(Arc<Action>),
    Static(Location),
}

#[derive(Clone)]
struct Node {
    path: String,
    type_name: String,
    preview: String,
    mutable: bool,
    target: Target,
}

impl Node {
    fn describe(&self) -> Value {
        let mut item = json!({
            "path": self.path,
            "type": self.type_name,
            "preview": self.preview,
            "mutable": self.mutable,
            "callable": matches!(self.target, Target::Action(_)),
        });
        if let Target::Action(action) = &self.target {
            item["description"] = json!(action.description);
        }
        item
    }
}

/// The result of one plan: what it did, and how to undo it.
#[derive(Clone)]
pub(crate) struct Group {
    pub id: String,
    pub intent: String,
    pub lifetime: String,
    pub results: Vec<OperationResult>,
    pub status: &'static str,
    undo: Vec<(Target, Scalar)>,
    expires_at: Option<f64>,
}

impl Group {
    pub(crate) fn summary(&self) -> Value {
        let done = self.results.iter().filter(|result| result.ok);
        let changes: Vec<String> = done.map(|r| format!("{} {}", r.op, r.path)).collect();
        let mut summary = json!({
            "id": self.id, "intent": self.intent, "lifetime": self.lifetime,
            "status": self.status, "changes": changes,
        });
        if let Some(at) = self.expires_at {
            summary["expires_in_s"] = json!((at - now()).round().max(0.0) as i64);
        }
        summary
    }

    fn is_revertible(&self) -> bool {
        self.status == "active" && !self.undo.is_empty()
    }
}

/// Runs a fixed set of operations on knobs, functions, and statics of the program.
pub(crate) struct RuntimeOperator {
    journal: Arc<Journal>,
    registry: Arc<Registry>,
    /// None while the debug information is still being read.
    map: Mutex<Option<Arc<LiveMap>>>,
    map_ready: Condvar,
    nodes: Mutex<Vec<Node>>,
    groups: Mutex<Vec<Group>>,
}

impl RuntimeOperator {
    pub(crate) fn new(journal: Arc<Journal>, registry: Arc<Registry>) -> Arc<Self> {
        Arc::new(Self {
            journal,
            registry,
            map: Mutex::new(None),
            map_ready: Condvar::new(),
            nodes: Mutex::default(),
            groups: Mutex::default(),
        })
    }

    pub(crate) fn set_map(&self, map: LiveMap) {
        *lock(&self.map) = Some(Arc::new(map));
        self.map_ready.notify_all();
    }

    fn map(&self) -> Arc<LiveMap> {
        let waited = self
            .map_ready
            .wait_timeout_while(lock(&self.map), MAP_WAIT, |map| map.is_none());
        let (map, _) = waited.unwrap_or_else(|poisoned| poisoned.into_inner());
        map.clone().unwrap_or_default()
    }

    // --- the live paths ---------------------------------------------------------

    /// Look at the program again. Declared knobs come first.
    fn refresh(&self) {
        let mut nodes = Vec::new();
        for knob in self.registry.knobs() {
            // A knob whose getter fails is not there.
            if let Ok(value) = knob.get() {
                nodes.push(Node {
                    path: format!("exposed:{}", knob.name),
                    type_name: knob.type_name.into(),
                    preview: value.show(),
                    mutable: true,
                    target: Target::Knob(knob),
                });
            }
        }
        for action in self.registry.actions() {
            nodes.push(Node {
                path: format!("action:{}", action.name),
                type_name: "function".into(),
                preview: action.description.clone(),
                mutable: false,
                target: Target::Action(action),
            });
        }
        for entry in self.map().look(MAX_NODES) {
            nodes.push(Node {
                path: entry.path,
                type_name: entry.type_name,
                preview: clip(&entry.preview, 500).to_string(),
                mutable: entry.mutable,
                target: Target::Static(entry.location),
            });
        }
        *lock(&self.nodes) = nodes;
    }

    /// The live paths, the most relevant to the query first.
    pub(crate) fn inventory(&self, query: &str, limit: usize) -> Vec<Value> {
        self.refresh();
        self.snapshot(query, limit, false)
    }

    /// Ranked by how many different words of the query a path has: a request in natural
    /// language matches no path as a whole.
    fn snapshot(&self, query: &str, limit: usize, only_matches: bool) -> Vec<Value> {
        let words = query_words(query);
        let nodes = lock(&self.nodes);
        let mut scored: Vec<(usize, &Node)> = nodes
            .iter()
            .map(|node| (relevance(node, &words), node))
            .filter(|(score, _)| *score > 0 || !only_matches)
            .collect();
        scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score)); // stable
        let best = scored.into_iter().take(limit);
        best.map(|(_, node)| node.describe()).collect()
    }

    fn node(&self, path: &str) -> Result<Node, String> {
        let nodes = lock(&self.nodes);
        let found = nodes.iter().find(|node| node.path == path).cloned();
        found.ok_or_else(|| {
            // The parts of a value behind a busy lock are not in the map.
            let locked = format!("<{LOCKED}>");
            let above = nodes.iter().find(|node| {
                node.preview == locked
                    && path
                        .strip_prefix(&node.path)
                        .is_some_and(|rest| rest.starts_with('/'))
            });
            match above {
                Some(node) => format!("{} is {LOCKED}", node.path),
                None => format!("live path not found: {path}"),
            }
        })
    }

    /// The knobs that the program declared.
    pub(crate) fn declared_knobs(&self) -> Vec<Value> {
        let knobs = self.registry.knobs().into_iter();
        knobs
            .filter_map(|knob| {
                let path = format!("exposed:{}", knob.name);
                Some(json!({
                    "path": path,
                    "type": knob.type_name,
                    "preview": knob.get().ok()?.show(),
                    "bounds": knob.bounds_json(),
                    "protected": protected(&path).is_some(),
                    "start": knob.start_json(),
                }))
            })
            .collect()
    }

    pub(crate) fn registry(&self) -> &Registry {
        &self.registry
    }

    fn read(&self, target: &Target) -> Result<(Option<Scalar>, String), String> {
        match target {
            Target::Knob(knob) => knob.get().map(|value| (Some(value.clone()), value.show())),
            Target::Static(location) => self.map().read(location),
            Target::Action(action) => Ok((None, action.description.clone())),
        }
    }

    fn write(&self, target: &Target, value: &Scalar) -> Result<Scalar, String> {
        match target {
            Target::Knob(knob) => knob.set(value),
            Target::Static(location) => self.map().write(location, value),
            Target::Action(_) => Err("a function is not assignable".into()),
        }
    }

    // --- operations ---------------------------------------------------------------

    /// Run the operations of one plan, in order, as one group.
    pub(crate) fn execute(
        self: &Arc<Self>,
        intent: &str,
        operations: &[Operation],
        lifetime: &str,
    ) -> Group {
        self.refresh();
        let mut group = Group {
            id: hex_id(10),
            intent: intent.into(),
            lifetime: lifetime.into(),
            results: Vec::new(),
            status: "active",
            undo: Vec::new(),
            expires_at: None,
        };
        for operation in operations {
            let result = self.execute_one(&mut group, operation);
            group.results.push(result);
        }
        let mut timer = None;
        if !group.results.iter().any(|result| result.ok) {
            group.status = "failed";
        } else if lifetime == "temporary" && !group.undo.is_empty() {
            let durations = operations
                .iter()
                .filter_map(|operation| operation.duration_s);
            let longest = durations
                .filter(|duration| *duration > 0.0 && duration.is_finite())
                .fold(0.0, f64::max);
            let duration = if longest > 0.0 {
                longest.min(1e9)
            } else {
                DEFAULT_TEMPORARY_S
            };
            group.expires_at = Some(now() + duration);
            timer = Some(duration);
        }
        lock(&self.groups).push(group.clone());
        if let Some(duration) = timer {
            self.expire_later(group.id.clone(), duration);
        }
        self.journal.write(
            "intervention",
            json!({
                "id": group.id,
                "knob": "runtime-group",
                "old": null,
                "new": results_json(&group.results),
                "prediction": {"intent": intent, "lifetime": lifetime},
                "status": group.status,
            }),
        );
        group
    }

    fn execute_one(&self, group: &mut Group, operation: &Operation) -> OperationResult {
        let (op, path) = (operation.op.as_str(), operation.path.as_str());
        if let Some(error) = &operation.decode_error {
            return OperationResult::failed(op, path, error.as_str());
        }
        match op {
            "search" => {
                let found = self.snapshot(&operation.query, 100, true);
                let detail = format!("found {} paths", found.len());
                return OperationResult::done(op, path, detail, json!(found));
            }
            "inspect" => {
                return match self.inspect(path) {
                    Ok(value) => OperationResult::done(op, path, "inspected live path", value),
                    Err(error) => OperationResult::failed(op, path, error),
                }
            }
            "revert" => return self.revert_operation(path),
            "emit" => {
                let message = match &operation.value {
                    Value::String(text) => text.clone(),
                    Value::Null => String::new(),
                    other => other.to_string(),
                };
                log::info(format!("operator receipt: {message}"));
                let value = json!(message);
                return OperationResult::done(op, "samantha.logger", "receipt emitted", value);
            }
            "set" | "call" => {}
            _ => {
                let error = format!("unsupported operation: {op}");
                return OperationResult::failed(op, path, error);
            }
        }
        let node = match self.node(path) {
            Ok(node) => node,
            Err(error) => return OperationResult::failed(op, path, error),
        };
        if let Some(reason) = protected(path) {
            return OperationResult::failed(op, path, reason);
        }
        let result = if op == "set" {
            self.set(group, &node, &operation.value)
        } else {
            call(&node, &operation.args)
        };
        result.unwrap_or_else(|error| OperationResult::failed(op, path, error))
    }

    fn inspect(&self, path: &str) -> Result<Value, String> {
        let mut node = self.node(path)?;
        let (_, preview) = self.read(&node.target)?;
        node.preview = clip(&preview, 2_000).to_string();
        Ok(node.describe())
    }

    fn set(
        &self,
        group: &mut Group,
        node: &Node,
        value: &Value,
    ) -> Result<OperationResult, String> {
        let wanted = Scalar::from_json(value)
            .ok_or_else(|| format!("{value} is not a number, a bool, or a string"))?;
        let (old, _) = self.read(&node.target)?;
        let old = old.ok_or("not assignable")?;
        let stored = self.write(&node.target, &wanted)?;
        let (current, _) = self.read(&node.target)?;
        let verified = current.as_ref() == Some(&stored);
        if verified {
            group.undo.push((node.target.clone(), old));
        }
        Ok(OperationResult {
            op: "set".into(),
            path: node.path.clone(),
            ok: verified,
            detail: if verified {
                "assignment verified".into()
            } else {
                "assignment did not persist".into()
            },
            verified,
            value: current.map(|value| value.to_json()).unwrap_or_default(),
        })
    }

    // --- undo ---------------------------------------------------------------------

    /// The groups whose changes are still in place, oldest first.
    pub(crate) fn revertible(&self) -> Vec<Group> {
        let groups = lock(&self.groups);
        groups
            .iter()
            .filter(|group| group.is_revertible())
            .cloned()
            .collect()
    }

    fn revert_operation(&self, target: &str) -> OperationResult {
        let candidates = self.revertible();
        let chosen = match target {
            "" | "last" => candidates.last(),
            id => candidates.iter().find(|group| group.id == id),
        };
        let Some(chosen) = chosen else {
            return OperationResult::failed("revert", target, "no active intervention matches");
        };
        if self.revert(&chosen.id, "operator request") {
            let detail = format!("reverted {} ({})", chosen.id, chosen.intent);
            OperationResult::done("revert", &chosen.id, detail, Value::Null)
        } else {
            OperationResult::failed("revert", &chosen.id, "revert failed")
        }
    }

    pub(crate) fn revert(&self, id: &str, reason: &str) -> bool {
        // Take the undo steps under the lock, so that two reverts cannot both run them;
        // write without it, because a setter of the program can take time.
        let undo = {
            let mut groups = lock(&self.groups);
            match groups.iter_mut().find(|group| group.id == id) {
                Some(group) if group.status != "reverted" => {
                    group.status = "reverted";
                    std::mem::take(&mut group.undo)
                }
                _ => return false,
            }
        };
        let mut verified = true;
        for (target, old) in undo.iter().rev() {
            let restored = self.write(target, old).is_ok()
                && matches!(self.read(target), Ok((Some(value), _)) if value == *old);
            verified &= restored;
        }
        if !verified {
            let mut groups = lock(&self.groups);
            if let Some(group) = groups.iter_mut().find(|group| group.id == id) {
                group.status = "revert_failed";
                group.undo = undo;
            }
        }
        self.journal.write(
            "revert",
            json!({"intervention_id": id, "reason": reason, "verified": verified}),
        );
        verified
    }

    fn expire_later(self: &Arc<Self>, id: String, duration: f64) {
        let operator = self.clone();
        let timer = std::thread::Builder::new().name("samantha-timer".into());
        let spawned = timer.spawn(move || {
            std::thread::sleep(Duration::from_secs_f64(duration));
            let reason = format!("temporary ({}s) elapsed", short_number(duration));
            operator.auto_revert(&id, &reason);
        });
        if let Err(error) = spawned {
            log::warning(format!("a temporary change will not expire: {error}"));
        }
    }

    /// Revert every active until_failure group.
    pub(crate) fn on_failure(&self, reason: &str) {
        let active: Vec<String> = lock(&self.groups)
            .iter()
            .filter(|group| group.lifetime == "until_failure" && group.is_revertible())
            .map(|group| group.id.clone())
            .collect();
        for id in active {
            self.auto_revert(&id, &format!("failure observed: {reason}"));
        }
    }

    fn auto_revert(&self, id: &str, reason: &str) {
        let intent = {
            let groups = lock(&self.groups);
            match groups
                .iter()
                .find(|group| group.id == id && group.is_revertible())
            {
                Some(group) => group.intent.clone(),
                None => return,
            }
        };
        if self.revert(id, reason) {
            log::info(format!("reverted intervention {id} ({intent}): {reason}"));
        } else {
            log::warning(format!(
                "could not revert intervention {id} ({intent}): {reason}"
            ));
        }
    }
}

fn call(node: &Node, args: &Args) -> Result<OperationResult, String> {
    let Target::Action(action) = &node.target else {
        return Err("target is not callable".into());
    };
    let value = action.call(args)?;
    let detail = "registered function returned";
    Ok(OperationResult::done("call", &node.path, detail, value))
}

pub(crate) fn results_json(results: &[OperationResult]) -> Value {
    results.iter().map(OperationResult::to_json).collect()
}

fn query_words(query: &str) -> Vec<String> {
    const COMMON: &[&str] = &[
        "an", "and", "are", "be", "can", "change", "could", "do", "for", "how", "in", "is", "it",
        "make", "me", "my", "of", "on", "or", "please", "set", "so", "that", "the", "this", "to",
        "what", "when", "with", "you",
    ];
    let mut words: Vec<String> = Vec::new();
    for word in query
        .to_lowercase()
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
    {
        let common = COMMON.contains(&word);
        if word.len() > 1 && !common && !words.iter().any(|known| known == word) {
            words.push(word.to_string());
        }
    }
    words
}

fn relevance(node: &Node, words: &[String]) -> usize {
    let path = node.path.to_lowercase();
    let detail = format!("{} {}", node.type_name, node.preview).to_lowercase();
    words
        .iter()
        .map(|word| {
            if path.contains(word) {
                2
            } else {
                usize::from(detail.contains(word))
            }
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::testing::TempDir;

    fn operator(dir: &TempDir) -> Arc<RuntimeOperator> {
        let registry = Arc::new(Registry::default());
        let operator = RuntimeOperator::new(Arc::new(Journal::new(dir.path(), None)), registry);
        operator.set_map(LiveMap::default());
        operator
    }

    fn knob(operator: &RuntimeOperator, name: &str, start: u64) -> Arc<AtomicU64> {
        let value = Arc::new(AtomicU64::new(start));
        let exposure = Exposure::of(name, value.clone(), (0, 100).into());
        operator.registry.expose(exposure);
        value
    }

    fn set(path: &str, value: Value) -> Operation {
        Operation {
            op: "set".into(),
            path: path.into(),
            value,
            ..Operation::default()
        }
    }

    fn op(op: &str, path: &str) -> Operation {
        Operation {
            op: op.into(),
            path: path.into(),
            ..Operation::default()
        }
    }

    #[test]
    fn a_set_is_verified_and_can_be_reverted() {
        let dir = TempDir::new();
        let operator = operator(&dir);
        let odds = knob(&operator, "odds", 60);
        let group = operator.execute("easier", &[set("exposed:odds", json!(80.0))], "process");
        assert_eq!(odds.load(Ordering::SeqCst), 80);
        assert_eq!(
            group.results[0].to_json(),
            json!({"op": "set", "path": "exposed:odds", "ok": true,
                   "detail": "assignment verified", "verified": true, "value": 80})
        );
        assert_eq!(operator.revertible().len(), 1);
        let back = operator.execute("undo", &[op("revert", "last")], "process");
        assert_eq!(
            back.results[0].detail,
            format!("reverted {} (easier)", group.id)
        );
        assert_eq!(odds.load(Ordering::SeqCst), 60);
        assert!(operator.revertible().is_empty());
        let again = operator.execute("undo", &[op("revert", &group.id)], "process");
        assert_eq!(again.results[0].detail, "no active intervention matches");
        let kinds: Vec<_> = operator
            .journal
            .recent(9)
            .iter()
            .map(|r| r["type"].clone())
            .collect();
        assert_eq!(
            kinds,
            ["intervention", "revert", "intervention", "intervention"]
        );
    }

    #[test]
    fn bad_operations_change_nothing() {
        let dir = TempDir::new();
        let operator = operator(&dir);
        let odds = knob(&operator, "odds", 60);
        let seed = knob(&operator, "seed", 1);
        let malformed = Operation {
            decode_error: Some("invalid value_json".into()),
            ..set("exposed:odds", Value::Null)
        };
        let group = operator.execute(
            "x",
            &[
                set("exposed:odds", json!(101)),
                set("exposed:odds", json!([1])),
                set("exposed:nothing", json!(1)),
                set("exposed:seed", json!(2)),
                malformed,
                op("call", "exposed:odds"),
                op("intercept", "exposed:odds"),
            ],
            "process",
        );
        let details: Vec<&str> = group.results.iter().map(|r| r.detail.as_str()).collect();
        assert_eq!(details[0], "101 is outside declared bounds (0, 100)");
        assert_eq!(details[1], "[1] is not a number, a bool, or a string");
        assert_eq!(details[2], "live path not found: exposed:nothing");
        assert!(details[3].starts_with("path is protected (matched 'seed' via /"));
        assert_eq!(details[4], "invalid value_json");
        assert_eq!(details[5], "target is not callable");
        assert_eq!(details[6], "unsupported operation: intercept");
        assert_eq!(group.status, "failed");
        assert_eq!(
            (odds.load(Ordering::SeqCst), seed.load(Ordering::SeqCst)),
            (60, 1)
        );
    }

    #[test]
    fn protected_words_are_whole_parts() {
        for path in [
            "exposed:seed",
            "static:app::tests::X",
            "exposed:eval-split",
            "a/ckpt",
        ] {
            assert!(protected(path).is_some(), "{path}");
        }
        for path in [
            "exposed:retrieval",
            "static:app::SEEDLING",
            "static:app::contest::X",
        ] {
            assert!(protected(path).is_none(), "{path}");
        }
    }

    #[test]
    fn temporary_and_until_failure_changes_end_by_themselves() {
        let dir = TempDir::new();
        let operator = operator(&dir);
        let (short, risky) = (knob(&operator, "short", 1), knob(&operator, "risky", 1));
        let change = Operation {
            duration_s: Some(0.2),
            ..set("exposed:short", json!(2))
        };
        let group = operator.execute("t", &[change], "temporary");
        assert!(group.expires_at.is_some());
        operator.execute("r", &[set("exposed:risky", json!(2))], "until_failure");
        assert_eq!(
            (short.load(Ordering::SeqCst), risky.load(Ordering::SeqCst)),
            (2, 2)
        );
        operator.on_failure("nan-inf");
        assert_eq!(risky.load(Ordering::SeqCst), 1);
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(short.load(Ordering::SeqCst), 1);
        let reasons: Vec<_> = operator
            .journal
            .recent(9)
            .iter()
            .filter_map(|row| row["reason"].as_str().map(String::from))
            .collect();
        assert_eq!(
            reasons,
            ["failure observed: nan-inf", "temporary (0.2s) elapsed"]
        );
    }

    #[test]
    fn actions_get_arguments_and_their_errors_are_results() {
        let dir = TempDir::new();
        let operator = operator(&dir);
        operator.registry.register(Action {
            name: "add".into(),
            description: "Add two numbers".into(),
            function: Box::new(|args| {
                let number = |at, name| args.get(at, name).and_then(Value::as_i64);
                let (a, b) = (number(0, "a").ok_or("a is missing")?, number(1, "b"));
                Ok(json!(a + b.expect("b is there")))
            }),
        });
        let call = |positional: Vec<Value>, named: Value| {
            let named = named.as_object().cloned().unwrap_or_default();
            let args = Args { positional, named };
            let operation = Operation {
                args,
                ..op("call", "action:add")
            };
            operator.execute("x", &[operation], "contextual").results[0].clone()
        };
        assert_eq!(call(vec![json!(1), json!(2)], json!({})).value, json!(3));
        assert_eq!(call(vec![json!(1)], json!({"b": 4})).value, json!(5));
        assert_eq!(call(vec![], json!({})).detail, "a is missing");
        assert_eq!(
            call(vec![json!(1)], json!({})).detail,
            "panicked: b is there"
        );
    }

    #[test]
    fn search_ranks_by_the_words_of_the_request() {
        let dir = TempDir::new();
        let operator = operator(&dir);
        for name in ["common_weight", "rare_weight", "other"] {
            knob(&operator, name, 1);
        }
        let found = operator.inventory("please raise the rare weight", 2);
        let paths: Vec<_> = found.iter().map(|item| item["path"].clone()).collect();
        assert_eq!(paths, ["exposed:rare_weight", "exposed:common_weight"]);
        let search = Operation {
            query: "rare".into(),
            ..op("search", "")
        };
        let group = operator.execute("x", &[search, op("inspect", "exposed:other")], "contextual");
        assert_eq!(group.results[0].detail, "found 1 paths");
        assert_eq!(group.results[1].value["preview"], "1");
        assert!(
            operator.revertible().is_empty(),
            "reads leave nothing to undo"
        );
    }
}
