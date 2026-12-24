//! A real program with Samantha in it, a scripted model, and the real client.

mod support;

use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::{json, Value};
use support::model::{Model, Reply, Request};
use support::{isolate, Host, CLIENT};

const WEIGHT: &str = "static:samantha_host_program::settings::WEIGHTS/rare";

fn plan(reply: &str, operations: Value) -> Reply {
    let intent = if operations == json!([]) {
        "converse"
    } else {
        "act"
    };
    Reply::Json(json!({
        "intent": intent, "reply": reply, "done": true, "lifetime": "process",
        "operations": operations,
    }))
}

fn set(path: &str, value: Value) -> Value {
    json!({
        "op": "set", "effect": "write", "path": path, "query": null,
        "value_json": value.to_string(), "args_json": null, "kwargs_json": null,
        "lifetime": "process", "duration_s": null, "reason": "test",
    })
}

/// A model with a script for the act turns; the rest is always the same.
fn model(plans: impl Fn(&Request) -> Reply + Send + Sync + 'static) -> Model {
    Model::start(move |request| match request.kind.as_str() {
        "check" => Reply::Text("{}".into()),
        "cold_start" => Reply::Json(json!({
            "summary": "A small trainer.", "architecture": [], "goals": [],
            "watching": ["fidelity/rare"], "knob_candidates": [], "protected": [],
            "ambiguities": [],
        })),
        "wake" => Reply::Json(json!({"assessment": "below target", "actions": []})),
        "plan" => plans(request),
        _ => Reply::Text("It worked.".into()),
    })
}

fn act(model: &Model) -> Vec<(&str, &str)> {
    vec![
        ("SAMANTHA", "act"),
        ("OPENAI_API_KEY", "sk-test-key"),
        (
            "SAMANTHA_BASE_URL",
            Box::leak(model.url.clone().into_boxed_str()),
        ),
    ]
}

#[test]
fn the_journal_is_complete_and_the_socket_is_gone_after_the_end() {
    let mut host = Host::start(&[("SAMANTHA", "observe")]);
    host.wait_for("attach: samantha --pid");
    for line in [
        "resident armed · mode=observe · pid=",
        "memory: ",
        "source: src/main.rs · files inventoried: 3 · goal: fidelity/rare reaches its target \
         (// daemon:) · directives: 2",
        "watching: stdout/stderr, numeric metrics, new warnings, panics, stalls, aspiration gaps",
    ] {
        host.wait_for(line);
    }
    host.send("fork");
    host.wait_for("forked");
    assert!(
        host.socket().exists(),
        "the end of a forked child changes nothing"
    );
    assert!(host.socket().with_extension("pid").exists());
    host.send("warn loss: 0.25");
    host.send("burst 2000");
    host.send("exit 7");
    assert_eq!(host.finish(), Some(7));
    assert!(!host.socket().exists() && !host.socket().with_extension("pid").exists());
    let printed: Vec<String> = (0..2000).map(|i| format!("count: {i}")).collect();
    assert_eq!(
        host.output()[1..],
        printed,
        "the program's output is unchanged"
    );
    let rows = host.journal();
    let metrics = |source: &str| {
        let rows = rows.iter().filter(|row| row["source"] == source);
        rows.map(|row| row["payload"]["text"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(metrics("stderr"), ["loss: 0.25"]);
    assert_eq!(
        metrics("stdout"),
        printed,
        "with the last line before the exit"
    );
}

#[test]
fn off_leaves_no_trace() {
    let mut host = Host::start(&[("SAMANTHA", "off")]);
    host.send("say hello");
    host.send("quit");
    assert_eq!(host.finish(), Some(0));
    assert_eq!(
        (host.output(), host.errors()),
        (vec!["hello".into()], vec![])
    );
    assert_eq!(std::fs::read_dir(&host.dir.0).unwrap().count(), 0);
}

#[test]
fn a_panic_is_a_finding() {
    let mut host = Host::start(&[("SAMANTHA", "observe")]);
    host.wait_for("attach:");
    host.send("panic");
    host.wait_for("a worker failed");
    host.finish();
    let rows = host.journal();
    let found = rows
        .iter()
        .find(|row| row["source"] == "sentinel")
        .expect("a sentinel row");
    assert_eq!(found["payload"]["sentinel"], "log-novelty");
}

/// The whole loop: the program prints a metric below its target, a sentinel fires, the
/// model sets a static that nobody declared, and the program's own numbers change.
#[test]
fn a_goal_gap_changes_an_undeclared_static() {
    let model = model(|request| {
        let context = request.context();
        let paths = context["live_paths"].as_array().unwrap();
        let weight = paths
            .iter()
            .find(|item| item["path"] == WEIGHT)
            .expect("the static");
        assert_eq!(
            (&weight["mutable"], &weight["preview"]),
            (&json!(true), &json!("1.0"))
        );
        plan("Raise the rare weight.", json!([set(WEIGHT, json!(4.5))]))
    });
    let mut settings = act(&model);
    settings.push(("SAMANTHA_AUTONOMY", "goal"));
    let mut host = Host::start(&settings);
    host.wait_for("live map: ");
    host.wait_for("cold-start analysis ready");
    (0..25).for_each(|_| host.send("step"));
    host.wait_for("fidelity/rare: 0.53  (target 0.95)");
    let line = host.wait_for("acted: Applied runtime intervention");
    assert!(line.ends_with("(process):"), "{line}");
    host.wait_for(&format!("✓ set {WEIGHT}: assignment verified → 4.5"));
    host.wait_for("the program heard: acted");
    host.send("step");
    host.wait_for("fidelity/rare: 0.95  (target 0.95)");
    host.send("show");
    host.wait_for("weights=Weights { common: 1.0, rare: 4.5 } odds=60");
    assert_eq!(host.finish(), Some(0));

    let requests = model.requests_of("plan");
    assert_eq!(
        requests.len(),
        1,
        "one turn, and no second plan after the change"
    );
    let context = requests[0].context();
    assert!(context["operator_request"].as_str().unwrap().starts_with(
        "Standing approval (SAMANTHA_AUTONOMY=goal): fidelity.rare is 0.53, below its target 0.95."
    ));
    assert_eq!(
        context["operator_intent"]["current_goal"],
        "fidelity/rare reaches its target"
    );
    let rows = host.journal();
    let applied = rows
        .iter()
        .find(|row| row["type"] == "intervention")
        .unwrap();
    assert_eq!(applied["new"][0]["verified"], true);
    let auto = rows.iter().filter(|row| row["direction"] == "auto").count();
    assert_eq!(auto, 1);
}

#[test]
fn a_miss_line_applies_the_prepared_move_and_a_slack_line_gives_some_back() {
    let model = model(|request| {
        let asked = request.context()["operator_request"]
            .as_str()
            .unwrap()
            .to_string();
        if asked.contains("plan your first move now") {
            plan("Fewer of them.", json!([set("exposed:odds", json!(195))]))
        } else if asked.contains("slack pattern") {
            plan("A little harder.", json!([set("exposed:odds", json!(100))]))
        } else {
            plan("Nothing to do.", json!([]))
        }
    });
    let mut settings = act(&model);
    settings.extend([
        ("SAMANTHA_AUTONOMY", "goal"),
        ("SAMANTHA_AUTONOMY_TRIGGER", "^too hard"),
        ("SAMANTHA_AUTONOMY_SLACK", "^too easy"),
        ("SAMANTHA_AUTONOMY_TRIGGER_DWELL", "10"),
    ]);
    let mut host = Host::start(&settings);
    host.wait_for(
        "miss lines: /^too hard/ · first move planned at startup · then one act turn per 10 s",
    );
    host.wait_for("slack lines: /^too easy/ · each can move one declared knob back");
    host.wait_for("first move ready: odds 60 → 195");
    host.wait_for("cold-start analysis ready");
    let before = model.requests().len();
    host.send("say too easy"); // every knob is at its start: nothing to give back
    host.send("say too hard: 3 misses");
    host.wait_for("✓ set exposed:odds: assignment verified → 195");
    assert_eq!(
        model.requests().len(),
        before,
        "the first move needs no model call"
    );
    host.send("show");
    host.wait_for("odds=195");
    std::thread::sleep(std::time::Duration::from_millis(10_100)); // the shared dwell
    host.send("say too easy");
    host.wait_for("✓ set exposed:odds: assignment verified → 100");
    host.send("show");
    host.wait_for("odds=100");
    assert_eq!(host.finish(), Some(0));
}

#[test]
fn a_program_without_debug_information_says_so_and_keeps_its_declared_knobs() {
    let folder = support::TempDir::new();
    let stripped = folder.0.join("stripped");
    let strip = Command::new("strip")
        .arg("--strip-debug")
        .arg("-o")
        .arg(&stripped)
        .arg(support::host())
        .status();
    if !strip.is_ok_and(|status| status.success()) {
        return; // no binutils here
    }
    let model = model(|request| {
        let paths = request.context()["live_paths"].clone();
        let names: Vec<_> = paths
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["path"].clone())
            .collect();
        assert_eq!(names, ["exposed:odds", "action:double"]);
        plan("Easier.", json!([set("exposed:odds", json!(90))]))
    });
    let host = Host::start_program(&stripped, &act(&model));
    host.wait_for(
        "live map: no debug information for this project in the program; only declared knobs \
         can change",
    );
    host.wait_for("cold-start analysis ready");
    assert!(chat(&host, CLIENT, &[], "easier please\nbye\n").contains("→ 90"));
}

/// Run a client against the host with this text as its input.
fn chat(host: &Host, program: &str, arguments: &[&str], input: &str) -> String {
    let mut command = Command::new(program);
    isolate(&mut command, &host.dir.0);
    let mut client = command
        .args(arguments)
        .args(["--pid", &host.pid().to_string()])
        .env("SAMANTHA", "off")
        .env("PYTHONPATH", concat!(env!("CARGO_MANIFEST_DIR"), "/../src"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("the client starts");
    client
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = client.wait_with_output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap()
}

fn conversation(client: &str, arguments: &[&str]) {
    let model = model(|request| {
        let context = request.context();
        match context["operator_request"].as_str().unwrap() {
            "help the rare region" => plan("Raise it.", json!([set(WEIGHT, json!(4.0))])),
            "double 21" => plan(
                "Done.",
                json!([{
                    "op": "call", "effect": "write", "path": "action:double", "query": null,
                    "value_json": null, "args_json": "[21]", "kwargs_json": null,
                    "lifetime": "contextual", "duration_s": null, "reason": "asked",
                }]),
            ),
            _ => plan("It trains a model.", json!([])),
        }
    });
    let host = Host::start(&act(&model));
    host.wait_for("cold-start analysis ready");
    let shown = chat(
        &host,
        client,
        arguments,
        "what is this?\nhelp the rare region\ndouble 21\n/goal more data\n/goal\n/resolve\nbye\n",
    );
    for text in [
        &format!("Connected to Samantha in process {}", host.pid()),
        "Mode: act · Model: gpt-5.6-terra",
        "It trains a model.",
        &format!("✓ set {WEIGHT}: assignment verified → 4.0"),
        "It worked.",
        "✓ call action:double: registered function returned → 42",
        "Goal updated: more data",
        "Current goal: more data",
        "No open flags.",
    ] {
        assert!(shown.contains(text), "no {text:?} in:\n{shown}");
    }
    host.wait_for("doubling 21");
}

#[test]
fn the_rust_client_can_attach() {
    conversation(CLIENT, &[]);
}

/// The two versions speak the same protocol and use the same folders.
#[test]
fn the_python_client_can_attach() {
    let version = Command::new("python3")
        .args(["-c", "import sys; sys.exit(sys.version_info < (3, 12))"])
        .status();
    if !version.is_ok_and(|status| status.success()) {
        eprintln!("skipped: no Python 3.12 or later");
        return;
    }
    // The module has no __main__ part, so `-m samantha.cli` would do nothing.
    let main = "import sys; from samantha.cli import main; sys.exit(main())";
    conversation("python3", &["-c", main]);
}

#[test]
fn the_client_lists_residents_and_continues_after_the_program_ended() {
    let model = model(|_| plan("", json!([])));
    let mut settings = act(&model);
    settings[0].1 = "advise";
    let mut host = Host::start(&settings);
    host.wait_for("cold-start analysis ready");
    let list = |host: &Host| {
        let mut command = Command::new(CLIENT);
        isolate(&mut command, &host.dir.0);
        let output = command.arg("--list").output().unwrap();
        String::from_utf8(output.stdout).unwrap()
    };
    assert_eq!(list(&host), format!("{}\n", host.pid()));

    let mut command = Command::new(CLIENT);
    isolate(&mut command, &host.dir.0);
    let mut client = command
        .envs(settings.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    host.finish();
    assert_eq!(list(&host), "");
    client
        .stdin
        .take()
        .unwrap()
        .write_all(b"are you there?\nexit\n")
        .unwrap();
    let output = client.wait_with_output().unwrap();
    let shown = String::from_utf8(output.stdout).unwrap();
    assert!(
        shown.contains("Continuing in detached chat mode"),
        "{shown}"
    );
    assert!(shown.contains("It worked."), "{shown}");
    let asked = &model.requests_of("chat")[0].content;
    assert!(asked.contains("Persisted theory:\n# Program theory"));
    assert!(asked.ends_with("Operator: are you there?"));
}
