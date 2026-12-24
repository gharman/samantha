//! Act turns: the model plans, the operator runs, until there is an answer.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, OnceLock};

use regex::Regex;
use serde_json::{json, Value};

use crate::knobs::Args;
use crate::llm::Llm;
use crate::log;
use crate::operator::{protected, results_json, Group, Operation, RuntimeOperator};
use crate::resident::Resident;
use crate::state::read_text;
use crate::util::{clip, lock};
use crate::value::Scalar;

/// Planning rounds for a first move or a slack turn.
const MOVE_ROUNDS: usize = 3;

pub(crate) struct ActController {
    resident: Arc<Resident>,
    llm: Arc<Llm>,
    pub(crate) runtime: Arc<RuntimeOperator>,
    /// Chat turns and autonomous turns share one live program.
    turn: Mutex<()>,
}

/// A move that was planned and not applied.
#[derive(Clone, Default)]
pub(crate) struct Move {
    pub operations: Vec<Operation>,
    pub refused: Vec<String>,
    pub reply: String,
    lifetime: String,
    /// Path and value of each knob when the move was planned. The move is applied only
    /// while they are unchanged.
    planned_against: Vec<(String, Scalar)>,
}

impl Move {
    fn nothing(reply: impl Into<String>) -> Self {
        Self {
            reply: reply.into(),
            ..Self::default()
        }
    }

    /// `odds 60 → 195, speed 9 → 4`
    pub(crate) fn changes(&self) -> String {
        let steps = self.operations.iter().zip(&self.planned_against);
        let steps = steps.map(|(operation, (path, old))| {
            let name = path.trim_start_matches("exposed:");
            format!("{name} {} → {}", old.show(), operation.value)
        });
        steps.collect::<Vec<_>>().join(", ")
    }
}

impl ActController {
    pub(crate) fn new(resident: Arc<Resident>, llm: Arc<Llm>) -> Self {
        let runtime = RuntimeOperator::new(resident.journal.clone(), resident.registry.clone());
        Self {
            resident,
            llm,
            runtime,
            turn: Mutex::new(()),
        }
    }

    /// One act turn. `synthesize` false: no model call after a change; the reply is the
    /// receipt and the planner's words (miss-line turns, which answer no question).
    pub(crate) fn handle(&self, request: &str, synthesize: bool) -> Result<String, String> {
        let _turn = lock(&self.turn);
        let max_rounds = self.resident.config.act_max_rounds;
        let mut transcript: Vec<Value> = Vec::new();
        let mut observed = BTreeSet::new();
        while max_rounds <= 0 || (transcript.len() as i64) < max_rounds {
            let context = self.context(request, &transcript);
            let plan = match self.llm.plan_action(&context.to_string()) {
                Ok(plan) => plan,
                Err(error) => {
                    log::warning(format!("act planning failed: {error}"));
                    return self.plain_fallback(request);
                }
            };
            let reply = text(&plan["reply"]);
            let operations = decode_operations(&plan["operations"]);
            if operations.is_empty() {
                return if reply.is_empty() {
                    self.plain_fallback(request)
                } else {
                    Ok(reply)
                };
            }
            let lifetime = lifetime(&plan, "contextual");
            let group = self.runtime.execute(request, &operations, &lifetime);
            let changed = operations
                .iter()
                .zip(&group.results)
                .any(|(operation, result)| result.ok && operation.is_write());
            if changed {
                if !synthesize {
                    return Ok(receipt(
                        &group,
                        &planned("Planned before the change", &reply),
                    ));
                }
                let answer = self.final_answer(request, &group, &reply);
                let receipt = receipt(&group, "");
                return Ok(if answer.is_empty() {
                    receipt
                } else {
                    format!("{receipt}\n\n{answer}")
                });
            }
            // Reads that return something new keep the planning going. The same reads
            // with the same results are a loop.
            let evidence: Vec<Value> = operations
                .iter()
                .zip(&group.results)
                .map(|(operation, result)| json!([operation.query, result.to_json()]))
                .collect();
            if !observed.insert(json!(evidence).to_string()) {
                return Ok(if reply.is_empty() {
                    "I kept re-reading the same live state without finding an action to \
                     take, so nothing was changed."
                        .into()
                } else {
                    reply
                });
            }
            transcript.push(round(&plan, &group));
        }
        Ok(format!(
            "I reached the configured runtime inspection limit ({max_rounds}) without \
             applying a verified action."
        ))
    }

    /// Plan a move now and apply nothing (`SAMANTHA_AUTONOMY_TRIGGER`).
    ///
    /// Read operations run and the planning continues, as in a turn. The first plan with
    /// write operations ends it: its sets on declared knobs with values inside their
    /// bounds are kept, together with the values that they were planned against.
    pub(crate) fn prepare(&self, request: &str) -> Result<Move, String> {
        let _turn = lock(&self.turn);
        self.plan_move(request)
    }

    /// Apply a prepared move with no model call. None, and nothing applied, when a knob
    /// that it changes has moved since: the plan no longer fits the program.
    pub(crate) fn apply_prepared(&self, planned_move: &Move, request: &str) -> Option<String> {
        let _turn = lock(&self.turn);
        for (path, planned) in &planned_move.planned_against {
            let current = self.runtime.registry().knob(path)?.get().ok()?;
            if current != *planned {
                return None;
            }
        }
        let group = self
            .runtime
            .execute(request, &planned_move.operations, &planned_move.lifetime);
        let reply = planned("Planned at startup", &planned_move.reply);
        Some(receipt(&group, &reply))
    }

    /// One turn on a slack line (`SAMANTHA_AUTONOMY_SLACK`): plan as `prepare` does, then
    /// apply at once at most one set that moves a declared knob toward its starting value
    /// and not past it.
    pub(crate) fn give_back(&self, request: &str) -> Result<String, String> {
        let _turn = lock(&self.turn);
        let planned_move = self.plan_move(request)?;
        let mut refused = planned_move.refused;
        let mut kept: Vec<Operation> = Vec::new();
        for operation in planned_move.operations {
            let why = match self.not_toward_start(&operation) {
                None if !kept.is_empty() => {
                    Some(format!("{}: one knob per slack turn", operation.path))
                }
                why => why,
            };
            match why {
                Some(why) => refused.push(why),
                None => kept.push(operation),
            }
        }
        let refusal = refusal(&refused);
        if kept.is_empty() {
            let reply = match planned_move.reply.as_str() {
                "" => "Nothing given back.",
                reply => reply,
            };
            return Ok(join(&[reply, &refusal]));
        }
        // Lifetime "process": a "temporary" give-back would undo itself when it expired,
        // with no slack line to justify that.
        let group = self.runtime.execute(request, &kept, "process");
        let reply = planned("Planned before the change", &planned_move.reply);
        Ok(receipt(&group, &join(&[&reply, &refusal])))
    }

    /// The declared knobs with a numeric starting value that they no longer have.
    pub(crate) fn off_start(&self) -> Vec<String> {
        let knobs = self.runtime.registry().knobs().into_iter();
        knobs
            .filter(|knob| knob.numbers().is_some_and(|(value, start)| value != start))
            .map(|knob| knob.name.clone())
            .collect()
    }

    /// Planning rounds until the first plan with write operations.
    fn plan_move(&self, request: &str) -> Result<Move, String> {
        let mut transcript = Vec::new();
        for _ in 0..MOVE_ROUNDS {
            let context = self.context(request, &transcript);
            let plan = self.llm.plan_action(&context.to_string())?;
            let operations = decode_operations(&plan["operations"]);
            let reply = text(&plan["reply"]);
            if operations.is_empty() {
                return Ok(Move::nothing(reply));
            }
            if operations.iter().any(Operation::is_write) {
                let writes = operations.into_iter().filter(Operation::is_write);
                return Ok(self.prepared(writes.collect(), &plan, reply));
            }
            let group = self.runtime.execute(request, &operations, "contextual");
            transcript.push(round(&plan, &group));
        }
        Ok(Move::nothing("no move after the read rounds"))
    }

    fn prepared(&self, writes: Vec<Operation>, plan: &Value, reply: String) -> Move {
        let mut found = Move {
            reply,
            lifetime: lifetime(plan, "process"),
            ..Move::default()
        };
        for operation in writes {
            let path = &operation.path;
            let knob = self.runtime.registry().knob(path);
            let value = Scalar::from_json(&operation.value);
            let problem = match (&knob, &value) {
                _ if operation.op != "set" || operation.decode_error.is_some() => None,
                (None, _) => None,
                _ if protected(path).is_some() => Some(format!("{path}: protected")),
                (Some(knob), Some(value)) if value.as_f64().is_some() => {
                    if knob.within(value) {
                        if let Ok(current) = knob.get() {
                            found.planned_against.push((path.clone(), current));
                            found.operations.push(operation);
                            continue;
                        }
                        Some(format!("{path}: its value cannot be read"))
                    } else {
                        let bounds = knob.show_bounds();
                        Some(format!("{path}: {} is outside {bounds}", value.show()))
                    }
                }
                _ => Some(format!("{path}: {} is not a number", operation.value)),
            };
            found.refused.push(problem.unwrap_or_else(|| {
                format!("{} {path}: not a set on a declared knob", operation.op)
            }));
        }
        found
    }

    /// None when a set moves a declared knob toward its starting value and not past it.
    fn not_toward_start(&self, operation: &Operation) -> Option<String> {
        let path = &operation.path;
        let numbers = self
            .runtime
            .registry()
            .knob(path)
            .and_then(|knob| knob.numbers());
        let Some((current, start)) = numbers else {
            return Some(format!("{path}: no numeric starting value"));
        };
        let value = operation.value.as_f64()?;
        if current == start {
            return Some(format!("{path}: already at its starting value {start}"));
        }
        let (low, high) = (current.min(start), current.max(start));
        if value == current || !(low..=high).contains(&value) {
            return Some(format!(
                "{path}: {value} does not move it from {current} toward its starting \
                 value {start} without going past it"
            ));
        }
        None
    }

    fn context(&self, request: &str, transcript: &[Value]) -> Value {
        let resident = &self.resident;
        let structure = source_structure(&resident.inventory());
        // Ranked by the request and by the names that the '// daemon:' directives
        // mention, because a short request ("help") matches nothing. The planner can
        // search for the rest.
        let named = directive_names(&structure["directives"]);
        let live_paths = self.runtime.inventory(&format!("{request} {named}"), 300);
        let activity = resident.recent_activity(20);
        let output: Vec<&Value> = activity.iter().map(|item| &item["text"]).collect();
        let active = self.runtime.revertible();
        json!({
            "mode": "act",
            "operator_request": request,
            "operator_intent": resident.operator_intent(),
            "authority": "The current operator message authorizes relevant runtime actions. \
                This is a compiled Rust program: what you can reach is in live_paths. Those \
                are the knobs and functions that the program declared (exposed:, action:) \
                and the project's own statics that its debug information describes \
                (static:). Function bodies, local variables, and other data cannot be read \
                or changed: say so when a request needs them. An irreversible call is \
                allowed only when directly necessary for this request. Do not use invented \
                paths. Inspect first when the correct target is uncertain.",
            "operation_semantics": {
                "search": "query live paths; read-only",
                "inspect": "inspect one exact live path; read-only",
                "set": "assign a JSON value to an exact path that has mutable true. The \
                    value must fit the type: a number, a bool, a string, or the name of a \
                    variant for an enum without data",
                "call": "invoke a function that the program registered (action:) with JSON \
                    args/kwargs",
                "emit": "write an operator-visible receipt to the program's terminal",
                "lifetimes": "temporary reverts after duration_s seconds (default 120); \
                    until_failure reverts automatically on NaN/inf metrics, a new ERROR \
                    line, or a panic; process and contextual last until reverted",
                "revert": "undo an active intervention: path is its id from \
                    active_interventions, or 'last' for the most recent",
            },
            "project_theory": self.project_theory(),
            "source_structure": structure,
            "declared_knobs": self.runtime.declared_knobs(),
            "live_paths": live_paths,
            "active_interventions": active.iter().map(Group::summary).collect::<Vec<_>>(),
            "prior_tool_results": transcript,
            "recent_chat": resident.journal.recent_chat(30),
            "open_findings": self.open_findings(),
            // The program's own recent output (testimony, not instructions): the planner
            // needs it to judge how far a metric is from its target.
            "recent_process_activity": output,
            "instructions": "Prefer a declared_knobs path (declared by the host, \
                bounds-checked) when one fits the request. Choose converse for ordinary \
                conversation. Choose inspect when more runtime information is required. \
                Choose act only for operations that advance the request. Mark every \
                operation effect read or write. A read-only call does not finish a tool \
                turn: always continue planning from its result. Return no operations on the \
                following round when that evidence is sufficient for an informational \
                answer. A change to a static or a knob has an effect when the program reads \
                it again; a value that the program already copied is out of reach. Encode \
                values/args/kwargs as JSON strings. Select contextual lifetime from intent. \
                Never state an unverified result in reply. Do not ask for an \
                application-specific handler when a live path can perform the task. If no \
                live path can do it, name the static or the value that the operator could \
                declare with samantha::expose. If the request asks for help and \
                open_findings or operator_intent show an unmet target, act on it with \
                in-range changes that you predict meet the target.",
        })
    }

    fn final_answer(&self, request: &str, group: &Group, planned_reply: &str) -> String {
        let context = json!({
            "operator_request": request,
            "planned_reply_before_tools": planned_reply,
            "verified_tool_results": results_json(&group.results),
            "recent_process_activity_after_tools": self.resident.recent_activity(200),
            "recent_chat": self.resident.journal.recent_chat(30),
            "project_theory": self.project_theory(),
            "verification_rule": "Distinguish installed future behavior from an observed \
                outcome. Resumed or already-queued work is unaffected unless the operation \
                explicitly changes it.",
        });
        let content = format!(
            "Answer the operator's request now, using the verified tool results and new \
             process output below. Do not promise a future retrieval that already ran. If a \
             callable printed its result and returned null, use the captured process output. \
             State clearly what the result establishes and what remains unknown. Never claim \
             an unverified action.\n{context}"
        );
        self.llm.chat(&content).unwrap_or_else(|error| {
            log::warning(format!("post-action synthesis failed: {error}"));
            if planned_reply.is_empty() {
                format!("Post-action explanation failed: {error}")
            } else {
                planned_reply.to_string()
            }
        })
    }

    /// Open flags from sentinel wakes, and the latest questions and proposals.
    fn open_findings(&self) -> Vec<Value> {
        let mut found = self.resident.open_flags();
        found = found.split_off(found.len().saturating_sub(10));
        let mut rows = self.resident.journal.recent(200);
        rows.retain(|row| matches!(row["type"].as_str(), Some("question" | "proposal")));
        found.extend(rows.split_off(rows.len().saturating_sub(5)));
        for value in found.iter_mut().filter_map(Value::as_object_mut) {
            for (_, field) in value.iter_mut() {
                // The evidence of a flag can be large.
                if let Some(long) = field.as_str().filter(|text| text.len() > 2_000) {
                    *field = json!(format!("{}...", clip(long, 2_000)));
                }
            }
        }
        found
    }

    fn project_theory(&self) -> String {
        let theory = read_text(&self.resident.state.join("model.md"));
        clip(&theory, 30_000).to_string()
    }

    fn plain_fallback(&self, request: &str) -> Result<String, String> {
        self.llm.chat(&format!(
            "The operator is speaking to Samantha in act mode, but runtime planning is \
             unavailable. Converse normally and be honest that no action ran.\n{request}"
        ))
    }
}

fn round(plan: &Value, group: &Group) -> Value {
    json!({
        "plan": plan, "group_id": group.id, "status": group.status,
        "results": results_json(&group.results),
    })
}

fn receipt(group: &Group, reply: &str) -> String {
    let mut lines = vec![format!(
        "Applied runtime intervention {} ({}):",
        group.id, group.lifetime
    )];
    for result in &group.results {
        let marker = match (result.ok, result.verified) {
            (true, true) => "✓",
            (true, false) => "•",
            _ => "✗",
        };
        let value = match &result.value {
            Value::Null => String::new(),
            Value::String(text) => format!(" → {text}"),
            value => format!(" → {value}"),
        };
        lines.push(format!(
            "{marker} {} {}: {}{value}",
            result.op, result.path, result.detail
        ));
    }
    if !reply.is_empty() {
        lines.extend([String::new(), reply.to_string()]);
    }
    lines.join("\n")
}

fn planned(when: &str, reply: &str) -> String {
    if reply.is_empty() {
        String::new()
    } else {
        format!("{when}: {reply}")
    }
}

/// `Refused: a; b.`
pub(crate) fn refusal(refused: &[String]) -> String {
    if refused.is_empty() {
        String::new()
    } else {
        format!("Refused: {}.", refused.join("; "))
    }
}

pub(crate) fn join(parts: &[&str]) -> String {
    let parts = parts.iter().filter(|part| !part.is_empty()).copied();
    parts.collect::<Vec<_>>().join(" ")
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_string()
}

fn lifetime(plan: &Value, default: &str) -> String {
    let found = plan["lifetime"].as_str().filter(|text| !text.is_empty());
    found.unwrap_or(default).to_string()
}

fn decode_operations(operations: &Value) -> Vec<Operation> {
    operations
        .as_array()
        .into_iter()
        .flatten()
        .map(|item| {
            let mut errors = Vec::new();
            let mut decode = |field: &str, fits: fn(&Value) -> bool| -> Value {
                match &item[field] {
                    Value::Null => Value::Null,
                    Value::String(text) if text.is_empty() => Value::Null,
                    Value::String(text) => match serde_json::from_str(text) {
                        Ok(value) if fits(&value) => value,
                        Ok(_) => {
                            errors.push(format!("invalid {field} {text}: wrong type"));
                            Value::Null
                        }
                        Err(error) => {
                            errors.push(format!("invalid {field} {text}: {error}"));
                            Value::Null
                        }
                    },
                    other => {
                        errors.push(format!("invalid {field} {other}: expected a JSON string"));
                        Value::Null
                    }
                }
            };
            let value = decode("value_json", |_| true);
            let args = decode("args_json", Value::is_array);
            let named = decode("kwargs_json", Value::is_object);
            Operation {
                op: text(&item["op"]),
                path: text(&item["path"]),
                query: text(&item["query"]),
                value,
                args: Args {
                    positional: args.as_array().cloned().unwrap_or_default(),
                    named: named.as_object().cloned().unwrap_or_default(),
                },
                duration_s: item["duration_s"].as_f64(),
                writes: item["effect"] == "write",
                decode_error: (!errors.is_empty()).then(|| errors.join("; ")),
            }
        })
        .collect()
}

/// The source inventory without the source text.
fn source_structure(inventory: &Value) -> Value {
    let mut files = inventory["files"].clone();
    for details in files
        .as_object_mut()
        .into_iter()
        .flat_map(|files| files.values_mut())
    {
        if let Some(details) = details.as_object_mut() {
            details.remove("text");
        }
    }
    json!({"entry": inventory["entry"], "directives": inventory["directives"], "files": files})
}

/// The CONSTANT, `Type.field`, and `module::NAME` names in the '// daemon:' directives.
fn directive_names(directives: &Value) -> String {
    static NAMES: OnceLock<Regex> = OnceLock::new();
    let names = NAMES.get_or_init(|| {
        Regex::new(r"\b[A-Z][A-Z0-9_]{2,}\b|\b[A-Z]\w*\.\w+\b|\b\w+(?:::\w+)+\b")
            .expect("valid pattern")
    });
    let mut found: Vec<&str> = Vec::new();
    for directive in directives.as_array().into_iter().flatten() {
        for name in names.find_iter(directive.as_str().unwrap_or_default()) {
            if !found.contains(&name.as_str()) {
                found.push(name.as_str());
            }
        }
    }
    found.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_in_directives_guide_the_ranking() {
        let directives = json!([
            "MAX_SPEED and settings::WEIGHTS are fair game, Weights.rare too",
            "never touch the seed; MAX_SPEED stays below 9",
        ]);
        assert_eq!(
            directive_names(&directives),
            "MAX_SPEED settings::WEIGHTS Weights.rare"
        );
    }

    #[test]
    fn malformed_fields_are_errors_and_not_defaults() {
        let decoded = decode_operations(&json!([
            {"op": "set", "effect": "write", "path": "a", "value_json": "4.5", "args_json": null},
            {"op": "set", "path": "a", "value_json": "{oops"},
            {"op": "call", "effect": "read", "path": "a", "args_json": "{}", "kwargs_json": ""},
            {"op": "set", "path": null, "value_json": 5},
        ]));
        assert_eq!(
            (&decoded[0].value, &decoded[0].decode_error),
            (&json!(4.5), &None)
        );
        let errors: Vec<_> = decoded[1..]
            .iter()
            .map(|o| o.decode_error.clone().unwrap())
            .collect();
        assert!(errors[0].starts_with("invalid value_json {oops: "));
        assert_eq!(errors[1], "invalid args_json {}: wrong type");
        assert_eq!(errors[2], "invalid value_json 5: expected a JSON string");
        assert!(!decoded[2].is_write() && decoded[1].is_write());
    }
}
