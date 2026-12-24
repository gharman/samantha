//! Wakes, act turns, and chat with a scripted model behind HTTP.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::cognition::Cognition;
use crate::config::Config;
use crate::knobs::{Exposure, Registry};
use crate::live::LiveMap;
use crate::llm::Llm;
use crate::resident::Resident;
use crate::sentinels::WakeEvent;
use crate::testing::model::{Model, Reply, Request};
use crate::testing::TempDir;
use crate::util::lock;

const ACT: [(&str, &str); 2] = [("SAMANTHA", "act"), ("SAMANTHA_AUTONOMY", "goal")];
const LINES: [(&str, &str); 4] = [
    ACT[0],
    ACT[1],
    ("SAMANTHA_AUTONOMY_TRIGGER", "^too hard"),
    ("SAMANTHA_AUTONOMY_SLACK", "^too easy"),
];

struct Stage {
    _dir: TempDir,
    resident: Arc<Resident>,
    cognition: Arc<Cognition>,
    model: Model,
    odds: Arc<AtomicU64>,
    speed: Arc<AtomicU64>,
}

fn stage(
    settings: &[(&str, &str)],
    script: impl Fn(&Request) -> Reply + Send + Sync + 'static,
) -> Stage {
    stage_with(settings, |_| (), script)
}

/// A resident with two knobs, odds and speed. It ends its startup before this returns.
fn stage_with(
    settings: &[(&str, &str)],
    change: impl FnOnce(&mut Config),
    script: impl Fn(&Request) -> Reply + Send + Sync + 'static,
) -> Stage {
    let dir = TempDir::new();
    let map: HashMap<String, String> = settings
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let mut config = Config::resolve(&|key| map.get(key).cloned(), dir.path(), dir.path());
    assert_eq!(config.warnings, [""; 0]);
    config.trigger_dwell = 0.2; // below the floor of the setting
    change(&mut config);
    let registry = Arc::new(Registry::default());
    let knob = |name: &str, start: u64| {
        let value = Arc::new(AtomicU64::new(start));
        registry.expose(Exposure::of(name, value.clone(), (1, 600).into()));
        value
    };
    let (odds, speed) = (knob("odds", 60), knob("speed", 9));
    let root = dir.path().to_path_buf();
    let resident = Resident::new(config, root.clone(), "key".into(), root, registry);
    let inventory = json!({
        "entry": "src/main.rs",
        "files": {"src/main.rs": {
            "text": "fn main() {}\n".repeat(2_000), "docstring": "Shoot aliens.",
            "imports": [], "outline": [], "help_strings": [],
        }},
        "directives": ["goal: the player survives", "odds are fair game"],
        "notes": [], "config": {}, "truncated": [],
    });
    resident.set_inventory(inventory).unwrap();
    resident.watch_lines();
    let model = Model::start(script);
    let llm = Llm::new("sk-test-key", "test-model", &model.url, 5.0);
    let cognition = resident.start_cognition(llm);
    if let Some(actuator) = &cognition.actuator {
        actuator.runtime.set_map(LiveMap::default());
    }
    let stage = Stage {
        _dir: dir,
        resident,
        cognition,
        model,
        odds,
        speed,
    };
    wait("startup", || {
        !stage.model.requests_of("cold_start").is_empty()
            || !stage.cognition.provider_ready() && !stage.model.requests().is_empty()
    });
    stage
}

fn wait(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "no {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

impl Stage {
    /// The texts of the chat rows in one direction.
    fn chat(&self, direction: &str) -> Vec<String> {
        let rows = self.resident.journal.recent_chat(100);
        let rows = rows.iter().filter(|row| row["direction"] == direction);
        rows.map(|row| row["text"].as_str().unwrap().to_string())
            .collect()
    }

    fn wait_for_replies(&self, count: usize) -> Vec<String> {
        wait(&format!("reply {count}"), || {
            self.chat("out").len() >= count
        });
        self.chat("out")
    }

    fn odds(&self) -> u64 {
        self.odds.load(Ordering::SeqCst)
    }

    /// Wait until a line can start a turn again.
    fn dwell(&self) {
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn plan(reply: &str, operations: Value) -> Reply {
    Reply::Json(json!({
        "intent": "act", "reply": reply, "done": true, "lifetime": "process",
        "operations": operations,
    }))
}

fn set(path: &str, value: Value) -> Value {
    json!({"op": "set", "effect": "write", "path": path, "value_json": value.to_string(),
           "lifetime": "process", "reason": ""})
}

/// Plans in this order, then plans that do nothing. Everything else is a quiet answer.
fn plans(plans: Vec<Reply>) -> impl Fn(&Request) -> Reply + Send + Sync + 'static {
    let queue = Mutex::new(VecDeque::from(plans));
    move |request| match request.kind.as_str() {
        "plan" => lock(&queue)
            .pop_front()
            .unwrap_or_else(|| plan("nothing", json!([]))),
        "chat" => Reply::Text("synthesis".into()),
        _ => Reply::Json(json!({"summary": "a game", "assessment": "ok", "actions": []})),
    }
}

fn gap() -> WakeEvent {
    let evidence = json!({"series": "score", "value": 0.5, "reference": 0.95});
    WakeEvent::new("gap", evidence)
}

// --- goal gaps -----------------------------------------------------------------------

#[test]
fn a_gap_gets_one_act_turn_per_dwell() {
    let stage = stage(
        &ACT,
        plans(vec![plan(
            "Easier.",
            json!([set("exposed:odds", json!(90))]),
        )]),
    );
    stage.cognition.wake(&gap());
    let reply = &stage.wait_for_replies(1)[0];
    assert!(
        reply.starts_with("Applied runtime intervention "),
        "{reply}"
    );
    assert!(reply.ends_with("✓ set exposed:odds: assignment verified → 90\n\nsynthesis"));
    assert_eq!(stage.odds(), 90);
    assert_eq!(
        stage.chat("auto"),
        [
            "Standing approval (SAMANTHA_AUTONOMY=goal): score is 0.5, below its target 0.95. If \
          the operator goal and the '// daemon:' directives allow a change that you predict \
          closes this gap, apply it now. Otherwise change nothing and say why."
        ]
    );
    stage.cognition.wake(&gap());
    stage
        .cognition
        .wake(&WakeEvent::new("stall", json!({"series": "other"})));
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(stage.chat("auto").len(), 1);
    let runtime = &stage.cognition.actuator.as_ref().unwrap().runtime;
    let group = runtime.revertible().remove(0);
    assert!(runtime.revert(&group.id, "test"));
    assert_eq!(stage.odds(), 60);
}

#[test]
fn a_gap_gets_no_turn_without_goal_autonomy_in_act_mode() {
    for settings in [&ACT[..1], &[("SAMANTHA", "advise"), ACT[1]]] {
        let stage = stage(settings, plans(vec![]));
        stage.cognition.wake(&gap());
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(stage.model.requests_of("plan").len(), 0);
        assert_eq!(stage.model.requests_of("wake").len(), 1);
    }
}

#[test]
fn an_unmet_target_gets_another_turn_after_the_dwell() {
    let stage = stage_with(&ACT, |config| config.autonomy_dwell = 0.3, plans(vec![]));
    let print = || {
        let line = "score: 0.5 (target 0.95)";
        (0..25).for_each(|_| stage.resident.print(line));
    };
    print();
    stage.wait_for_replies(1);
    std::thread::sleep(Duration::from_millis(350));
    print();
    assert_eq!(stage.wait_for_replies(2), ["nothing", "nothing"]);
}

#[test]
fn a_failed_autonomous_turn_is_reported() {
    let stage = stage(&ACT, |request| match request.kind.as_str() {
        "plan" | "chat" => Reply::Error(500, "down".into()),
        _ => Reply::Json(json!({"actions": []})),
    });
    stage.cognition.wake(&gap());
    let failure = "OpenAI API returned HTTP 500: down";
    assert_eq!(
        stage.wait_for_replies(1),
        [format!("Autonomous act turn failed: {failure}")]
    );
    wait("notice", || {
        stage.cognition.drain_notices() == [format!("act failed: {failure}")]
    });
}

// --- miss lines ------------------------------------------------------------------------

#[test]
fn the_first_miss_uses_the_prepared_move_and_later_ones_plan_live() {
    let stage = stage(
        &LINES,
        plans(vec![
            plan("Fewer.", json!([set("exposed:odds", json!(195))])),
            plan("Slower.", json!([set("exposed:speed", json!(4))])),
        ]),
    );
    let ready = stage.wait_for_replies(1);
    assert_eq!(
        ready[0],
        "First move ready (applied at the first miss): odds 60 → 195."
    );
    assert_eq!(stage.odds(), 60, "nothing changes at startup");
    let asked = stage.model.requests().len();
    stage.resident.print("too hard: 1");
    let reply = &stage.wait_for_replies(2)[1];
    assert!(
        reply.ends_with("→ 195\n\nPlanned at startup: Fewer."),
        "{reply}"
    );
    assert_eq!((stage.odds(), stage.model.requests().len()), (195, asked));
    stage.resident.print("too hard: 2"); // inside the dwell: counted, no turn
    stage.dwell();
    stage.resident.print("too hard: 3");
    let reply = &stage.wait_for_replies(3)[2];
    assert!(
        reply.ends_with("→ 4\n\nPlanned before the change: Slower."),
        "{reply}"
    );
    assert_eq!(stage.speed.load(Ordering::SeqCst), 4);
    assert!(stage.chat("auto")[2].contains(
        "the program printed 2 line(s) that match the operator's miss pattern '^too hard'"
    ));
    assert_eq!(stage.model.requests_of("chat").len(), 0, "no synthesis");
}

#[test]
fn a_prepared_move_is_dropped_when_its_knob_moved() {
    let stage = stage(
        &LINES,
        plans(vec![
            plan("Fewer.", json!([set("exposed:odds", json!(195))])),
            plan("Again.", json!([set("exposed:odds", json!(300))])),
        ]),
    );
    stage.wait_for_replies(1);
    stage.odds.store(100, Ordering::SeqCst);
    stage.resident.print("too hard");
    let replies = stage.wait_for_replies(3);
    assert!(replies[1].starts_with("The first move was not applied: a knob it changes moved"));
    assert!(replies[2].ends_with("→ 300\n\nPlanned before the change: Again."));
}

#[test]
fn a_prepared_move_keeps_only_sets_on_declared_knobs_inside_their_bounds() {
    let call = json!({"op": "call", "effect": "write", "path": "action:x", "args_json": "[]"});
    let stage = stage(
        &LINES,
        plans(vec![plan(
            "Several.",
            json!([
                set("exposed:odds", json!(601)),
                set("static:game::ODDS", json!(1)),
                set("exposed:odds", json!("many")),
                call,
                set("exposed:speed", json!(5)),
            ]),
        )]),
    );
    assert_eq!(
        stage.wait_for_replies(1)[0],
        "First move ready (applied at the first miss): speed 9 → 5. Refused: exposed:odds: 601 \
         is outside (1, 600); set static:game::ODDS: not a set on a declared knob; \
         exposed:odds: \"many\" is not a number; call action:x: not a set on a declared knob."
    );
}

#[test]
fn a_miss_during_the_planning_waits_for_the_first_move() {
    let stage = stage(&LINES, |request| match request.kind.as_str() {
        "plan" => {
            std::thread::sleep(Duration::from_millis(300));
            plan("Fewer.", json!([set("exposed:odds", json!(195))]))
        }
        _ => Reply::Json(json!({"actions": []})),
    });
    stage.resident.print("too hard");
    let replies = stage.wait_for_replies(2);
    assert!(replies[1].contains("Planned at startup"), "{replies:?}");
    assert_eq!(stage.model.requests_of("plan").len(), 1);
}

#[test]
fn a_failed_preparation_leaves_a_live_turn_for_the_first_miss() {
    let first = Reply::Error(500, "down".into());
    let second = plan("Fewer.", json!([set("exposed:odds", json!(195))]));
    let stage = stage(&LINES, plans(vec![first, second]));
    assert_eq!(
        stage.wait_for_replies(1)[0],
        "No first move planned: planning failed"
    );
    stage.resident.print("too hard");
    stage.wait_for_replies(2);
    assert_eq!(stage.odds(), 195);
}

#[test]
fn lines_are_ignored_while_silenced_or_before_the_model_check() {
    let stage = stage(&LINES, |request| match request.kind.as_str() {
        "check" => Reply::Error(401, "no".into()),
        _ => plan("nothing", json!([])),
    });
    wait("failed check", || !stage.cognition.provider_ready());
    assert!(!stage.cognition.on_trigger() && !stage.cognition.on_slack());

    let stage = self::stage(&LINES, plans(vec![]));
    stage.wait_for_replies(1);
    stage.odds.store(100, Ordering::SeqCst);
    stage.resident.silence(60.0);
    assert!(!stage.cognition.on_trigger() && !stage.cognition.on_slack());
    stage.resident.silence(0.0);
    assert!(stage.cognition.on_trigger());
    assert!(
        !stage.cognition.on_slack(),
        "one turn at a time, and one dwell for both"
    );
}

// --- slack lines -------------------------------------------------------------------------

#[test]
fn a_slack_line_gives_back_one_knob_and_never_goes_past_its_start() {
    let sets = |sets: Value| plan("Harder.", sets);
    let stage = stage(
        &LINES[..],
        plans(vec![
            plan("no first move", json!([])),
            sets(json!([
                set("exposed:odds", json!(120)),
                set("exposed:speed", json!(8)),
            ])),
            sets(json!([set("exposed:odds", json!(50))])),
            sets(json!([
                set("exposed:odds", json!(300)),
                set("exposed:speed", json!(8.5))
            ])),
        ]),
    );
    stage.wait_for_replies(1);
    let slack = |replies: usize| {
        stage.dwell();
        stage.resident.print("too easy");
        stage.wait_for_replies(replies).pop().unwrap()
    };
    stage.resident.print("too easy");
    stage.dwell();
    assert_eq!(
        stage.model.requests_of("plan").len(),
        1,
        "every knob is at its start"
    );

    stage.odds.store(195, Ordering::SeqCst);
    stage.speed.store(4, Ordering::SeqCst);
    let reply = slack(2);
    assert!(reply.contains("(process):\n✓ set exposed:odds: assignment verified → 120"));
    assert!(reply.ends_with(
        "Planned before the change: Harder. Refused: exposed:speed: one knob per slack turn."
    ));
    assert!(stage.chat("auto")[1].contains("not at their starting value: odds, speed."));
    let past = "exposed:odds: 50 does not move it from 120 toward its starting value 60 \
                without going past it";
    assert_eq!(slack(3), format!("Harder. Refused: {past}."));
    assert!(slack(4).contains("exposed:odds: 300 does not move it from 120 toward"));
    assert_eq!((stage.odds(), stage.speed.load(Ordering::SeqCst)), (120, 4));
}

// --- wakes ---------------------------------------------------------------------------------

#[test]
fn a_wake_knows_the_goal_the_directives_and_the_knobs() {
    let answers = Mutex::new(VecDeque::from([
        json!([
            {"type": "flag", "flag_id": "", "summary": "too slow", "evidence": "e", "prediction": ""},
            {"type": "flag", "flag_id": "", "summary": "over the budget", "evidence": "", "prediction": ""},
            {"type": "question", "flag_id": "", "summary": "why?", "evidence": "", "prediction": ""},
        ]),
        json!([]),
    ]));
    let open = Arc::new(Mutex::new(String::new()));
    let id = open.clone();
    let stage = stage_with(
        &[("SAMANTHA", "advise"), ("SAMANTHA_FLAG_BUDGET", "1")],
        |_| (),
        move |request| match request.kind.as_str() {
            "wake" => {
                let next = lock(&answers).pop_front().unwrap_or_else(|| {
                    json!([{"type": "resolve", "flag_id": lock(&id).clone(), "summary": "fixed"}])
                });
                Reply::Json(json!({"assessment": "", "actions": next}))
            }
            _ => Reply::Json(json!({"summary": "a game"})),
        },
    );
    stage.cognition.wake(&gap());
    let flags = stage.cognition.open_flags();
    assert_eq!(flags.len(), 1);
    assert_eq!(
        (&flags[0]["summary"], &flags[0]["status"]),
        (&json!("too slow"), &json!("open"))
    );
    assert!(flags[0].get("flag_id").is_none());
    assert_eq!(
        stage.cognition.drain_notices(),
        ["flag: too slow", "question: why?"]
    );
    stage.cognition.wake(&gap());
    let context = stage.model.requests_of("wake")[1].context();
    assert_eq!(
        context["operator_intent"]["current_goal"],
        "the player survives"
    );
    assert_eq!(context["operator_directives"][1], "odds are fair game");
    assert_eq!(
        context["declared_knobs"][0],
        json!({"name": "odds", "value": 60, "bounds": [1, 600], "start": 60})
    );
    assert_eq!(context["open_flags"][0]["summary"], "too slow");
    *lock(&open) = flags[0]["id"].as_str().unwrap().into();
    stage.cognition.wake(&gap());
    assert!(stage.cognition.open_flags().is_empty());
    assert_eq!(stage.cognition.drain_notices(), ["resolved: too slow"]);
    let kinds: Vec<_> = stage
        .resident
        .journal
        .recent(99)
        .iter()
        .map(|r| r["type"].clone())
        .collect();
    for kind in ["wake", "flag", "question", "flag_resolved", "inference"] {
        assert!(kinds.contains(&json!(kind)), "{kind}");
    }
}

#[test]
fn wakes_respect_the_budget_and_silence() {
    let settings = [("SAMANTHA", "advise"), ("SAMANTHA_MAX_WAKES_PER_HOUR", "1")];
    let stage = stage(&settings, plans(vec![]));
    stage.resident.silence(60.0);
    stage.cognition.wake(&gap());
    assert_eq!(stage.model.requests_of("wake").len(), 0);
    stage.resident.silence(0.0);
    stage.cognition.wake(&gap());
    stage.cognition.wake(&gap());
    assert_eq!(stage.model.requests_of("wake").len(), 1);
}

#[test]
fn until_failure_changes_end_at_a_bad_line() {
    let stage = stage(&ACT, plans(vec![]));
    let runtime = &stage.cognition.actuator.as_ref().unwrap().runtime;
    let change = crate::operator::Operation {
        op: "set".into(),
        path: "exposed:odds".into(),
        value: json!(90),
        ..Default::default()
    };
    runtime.execute("risky", &[change], "until_failure");
    stage.resident.print("level: info, user: nancy, WARN slow");
    assert_eq!(stage.odds(), 90);
    stage.resident.print("loss: NaN");
    assert_eq!(stage.odds(), 60);
}

// --- the cold start and the chat ---------------------------------------------------------------

#[test]
fn the_cold_start_writes_a_theory_from_a_cut_inventory() {
    let stage = stage(&ACT[..1], plans(vec![]));
    let theory = stage.resident.state.join("model.md");
    let read = || crate::state::read_text(&theory);
    wait("theory", || read().contains("Analyzed 1 project files."));
    assert!(read().starts_with("# Program theory\n\n## Summary\n\na game\n"));
    let request = &stage.model.requests_of("cold_start")[0];
    let sent = &request.context()["source_inventory"];
    let excerpt = sent["files"]["src/main.rs"]["source_excerpt"]
        .as_str()
        .unwrap();
    assert_eq!(
        (excerpt.len(), &sent["truncated"]),
        (20_000, &json!(["src/main.rs"]))
    );
    assert!(sent["files"]["src/main.rs"].get("text").is_none());
    assert!(request
        .content
        .contains("'// daemon:' comments in project source"));
}

#[test]
fn chat_answers_in_advise_mode_also_without_an_analysis() {
    let stage = stage(&[("SAMANTHA", "advise")], |request| {
        match request.kind.as_str() {
            "cold_start" => Reply::Error(500, "slow".into()),
            "chat" if request.content.contains("fail now") => Reply::Error(429, "wait".into()),
            "chat" => Reply::Text("a joke".into()),
            _ => Reply::Json(json!({})),
        }
    });
    stage.resident.print("score: 7");
    assert_eq!(stage.cognition.chat("tell me a joke"), Ok("a joke".into()));
    let context = stage.model.requests_of("chat")[0].context();
    assert_eq!(context["operator_question"], "tell me a joke");
    assert_eq!(context["recent_process_activity"][0]["text"], "score: 7");
    let briefing = context["project_context"].as_str().unwrap();
    for text in [
        "Purpose from the entry source: Shoot aliens.",
        "metric series: score.",
    ] {
        assert!(briefing.contains(text), "{briefing}");
    }
    let failed = stage.cognition.chat("fail now").unwrap();
    assert!(failed.starts_with("Model request failed: OpenAI API returned HTTP 429: wait\n\nMy"));
}

#[test]
fn a_failed_model_check_is_the_answer() {
    let stage = stage(&[("SAMANTHA", "advise")], |_| {
        Reply::Error(401, "bad key".into())
    });
    wait("answer", || {
        stage.cognition.chat("hi")
            == Ok("Cognition is unavailable: OpenAI API returned HTTP 401: bad key".into())
    });
    stage.cognition.wake(&gap());
    assert_eq!(stage.model.requests_of("wake").len(), 0);
}

#[test]
fn an_act_turn_continues_after_reads_and_stops_when_they_repeat() {
    let search = || {
        let search = json!([{"op": "search", "effect": "read", "query": "odds"}]);
        plan("", search)
    };
    let stage = stage(
        &ACT[..1],
        plans(vec![
            search(),
            plan("Done.", json!([set("exposed:odds", json!(70))])),
            search(),
            search(),
            plan(
                "Undo.",
                json!([{"op": "revert", "effect": "write", "path": "last"}]),
            ),
        ]),
    );
    let reply = stage.cognition.chat("make it easier").unwrap();
    assert!(reply.contains("→ 70"), "{reply}");
    let second = stage.model.requests_of("plan")[1].context();
    let found = &second["prior_tool_results"][0]["results"][0]["value"];
    assert_eq!(found[0]["path"], "exposed:odds");
    let reply = stage.cognition.chat("look twice").unwrap();
    assert!(reply.starts_with("I kept re-reading the same live state"));
    let reply = stage.cognition.chat("undo that").unwrap();
    assert!(reply.contains("(make it easier)"), "{reply}");
    assert_eq!(stage.odds(), 60);
    let context = stage.model.requests_of("plan").last().unwrap().context();
    assert_eq!(
        context["active_interventions"][0]["changes"],
        json!(["set exposed:odds"])
    );
}

#[test]
fn act_rounds_are_capped() {
    let settings = [("SAMANTHA", "act"), ("SAMANTHA_ACT_MAX_ROUNDS", "2")];
    let count = AtomicU64::new(0);
    let stage = stage(&settings, move |request| match request.kind.as_str() {
        "plan" => {
            let query = format!("odds {}", count.fetch_add(1, Ordering::SeqCst));
            plan(
                "",
                json!([{"op": "search", "effect": "read", "query": query}]),
            )
        }
        _ => Reply::Json(json!({})),
    });
    assert_eq!(
        stage.cognition.chat("go on").unwrap(),
        "I reached the configured runtime inspection limit (2) without applying a verified action."
    );
}
