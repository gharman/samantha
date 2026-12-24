//! Bounded inventory of the project's source, and the `// daemon:` directives.
//!
//! The outline is made with line patterns and not with a parser. It is a map for the
//! model, which also gets the source itself, and rustfmt puts top-level items at the
//! start of a line.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::identity::resolve;
use crate::state::read_text;
use crate::util::clip;

const BUDGET: usize = 180_000;
const IGNORED_FOLDERS: [&str; 6] = ["target", "node_modules", "build", "dist", "vendor", "venv"];

struct Patterns {
    directive: Regex,
    note: Regex,
    item: Regex,
    import: Regex,
    module: Regex,
    help: Regex,
    parameter: Regex,
}

fn patterns() -> &'static Patterns {
    static PATTERNS: OnceLock<Patterns> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let build = |text: &str| Regex::new(text).expect("valid pattern");
        Patterns {
            directive: build(r"(?m)^[ \t]*//[/!]?[ \t]*daemon:[ \t]*(\S.*)$"),
            note: build(r"(?mi)^[ \t]*//.*\b(?:TODO|FIXME)\b.*$"),
            item: build(
                r#"^(?:pub(?:\([^)]*\))?\s+)?(?:(?:default|async|unsafe|const|extern(?:\s+"[^"]*")?)\s+)*(fn|struct|enum|union|trait|mod|static|const|type|impl|macro_rules!)\s*(.*)$"#,
            ),
            import: build(r"(?m)^\s*(?:pub(?:\([^)]*\))?\s+)?use\s+([\w:]+)"),
            module: build(r"(?m)^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;"),
            help: build(
                r#"\b(?:help|long_help|about|long_about|description)\s*(?:=|\()\s*"((?:[^"\\]|\\.)*)""#,
            ),
            parameter: build(r"(?:^|,)\s*(?:mut\s+)?(\w+)\s*:"),
        }
    })
}

/// Read the entry file and its modules first, then the rest of the project.
pub(crate) fn read_source(entry: &Path, root: &Path) -> Value {
    read_within(entry, root, BUDGET)
}

fn read_within(entry: &Path, root: &Path, budget: usize) -> Value {
    let (entry, root) = (resolve(entry), resolve(root));
    let relative = |path: &Path| {
        let short = path.strip_prefix(&root).unwrap_or(path);
        short.display().to_string()
    };
    let mut files = Map::new();
    let (mut directives, mut notes, mut truncated) = (Vec::new(), Vec::new(), Vec::new());
    let mut config = json!({});
    let mut remaining = budget;
    for path in ordered(&entry, &root) {
        if remaining == 0 {
            truncated.push(relative(&path));
            continue;
        }
        let text = read_text(&path);
        let included = clip(&text, remaining);
        remaining -= included.chars().count();
        if included.len() < text.len() {
            truncated.push(relative(&path));
        }
        let patterns = patterns();
        let captured = |pattern: &Regex| -> Vec<String> {
            let found = pattern.captures_iter(included);
            found
                .map(|captures| captures[1].trim().to_string())
                .collect()
        };
        let is_source = path.extension().is_some_and(|extension| extension == "rs");
        let mut details = json!({
            "text": included, "docstring": null, "imports": [], "outline": [],
            "help_strings": [],
        });
        if is_source {
            let mut imports = captured(&patterns.module);
            imports.extend(captured(&patterns.import));
            details["docstring"] = json!(module_docs(included));
            details["imports"] = json!(imports);
            details["outline"] = json!(outline(included));
            details["help_strings"] = captured(&patterns.help)
                .iter()
                .map(|text| clip(text, 500))
                .collect();
            directives.extend(captured(&patterns.directive));
            notes.extend(
                patterns
                    .note
                    .find_iter(included)
                    .map(|m| m.as_str().to_string()),
            );
        } else if path.ends_with("Cargo.toml") {
            config = manifest_settings(included);
        }
        files.insert(relative(&path), details);
    }
    json!({
        "entry": relative(&entry),
        "files": files,
        "directives": directives,
        "notes": notes,
        "config": config,
        "truncated": truncated,
    })
}

/// `[package.metadata.samantha]` of the manifest, with the values as written.
fn manifest_settings(text: &str) -> Value {
    let mut settings = Map::new();
    let mut inside = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            inside = line == "[package.metadata.samantha]";
        } else if let Some((key, value)) = line.split_once('=').filter(|_| inside) {
            settings.insert(key.trim().into(), json!(value.trim()));
        }
    }
    Value::Object(settings)
}

fn ordered(entry: &Path, root: &Path) -> Vec<PathBuf> {
    let mut found = modules(entry, root);
    let known: HashSet<PathBuf> = found.iter().cloned().collect();
    let mut rest: Vec<(u64, PathBuf)> = source_files(root)
        .into_iter()
        .filter(|path| !known.contains(path))
        .map(|path| (path.metadata().map(|data| data.len()).unwrap_or(0), path))
        .collect();
    rest.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    found.extend(rest.into_iter().map(|(_, path)| path));
    let documents = ["README.md", "Cargo.toml"].map(|name| root.join(name));
    found.extend(documents.into_iter().filter(|path| path.is_file()));
    found
}

/// The entry file and the files that its `mod name;` lines reach.
fn modules(entry: &Path, root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = VecDeque::from([entry.to_path_buf()]);
    while let Some(path) = pending.pop_front() {
        if found.contains(&path) || !path.is_file() || !path.starts_with(root) {
            continue;
        }
        let folder = path.parent().unwrap_or(root).to_path_buf();
        let stem = path.file_stem().unwrap_or_default().to_os_string();
        let text = read_text(&path);
        for captures in patterns().module.captures_iter(&text) {
            let name = &captures[1];
            for base in [folder.clone(), folder.join(&stem)] {
                pending.push_back(base.join(format!("{name}.rs")));
                pending.push_back(base.join(name).join("mod.rs"));
            }
        }
        found.push(path);
    }
    found
}

/// Every `.rs` file below the root, without build output and hidden folders. Only the
/// folders below the root count: the project itself can be in a hidden folder.
fn source_files(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(folder) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let (path, name) = (entry.path(), entry.file_name());
            let name = name.to_string_lossy();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if !name.starts_with('.') && !IGNORED_FOLDERS.contains(&name.as_ref()) {
                    pending.push(path);
                }
            } else if kind.is_file() && name.ends_with(".rs") {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

/// The `//!` lines at the top of a file.
fn module_docs(text: &str) -> Option<String> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .skip_while(|line| line.is_empty() || line.starts_with("#!["))
        .map_while(|line| line.strip_prefix("//!"))
        .map(str::trim)
        .collect();
    let docs = lines.join("\n").trim().to_string();
    (!docs.is_empty()).then_some(docs)
}

/// Top-level items, without the bodies of functions.
fn outline(text: &str) -> Vec<Value> {
    let mut found = Vec::new();
    let mut docs: Vec<&str> = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    for (index, line) in lines.iter().enumerate() {
        if let Some(doc) = line.strip_prefix("///") {
            docs.push(doc.trim());
            continue;
        }
        if line.starts_with("#[") {
            continue; // an attribute between the documentation and its item
        }
        if let Some(captures) = patterns().item.captures(line) {
            let (kind, rest) = (&captures[1], captures[2].trim());
            let name = match kind {
                "impl" => rest.trim_end_matches('{').trim(),
                _ => rest
                    .trim_start_matches("mut ")
                    .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .next()
                    .unwrap_or_default(),
            };
            let kind = match kind {
                "fn" => "function",
                "macro_rules!" => "macro",
                other => other,
            };
            let mut item = BTreeMap::from([
                ("kind", json!(kind)),
                ("name", json!(name)),
                ("line", json!(index + 1)),
            ]);
            if !docs.is_empty() {
                item.insert("docstring", json!(clip(&docs.join("\n"), 500)));
            }
            if kind == "function" {
                item.insert("parameters", json!(parameters(&lines[index..])));
            } else if matches!(kind, "static" | "const") {
                item.insert("declaration", json!(clip(line, 200)));
            }
            found.push(json!(item));
        }
        docs.clear();
    }
    found
}

fn parameters(lines: &[&str]) -> Vec<String> {
    let head = lines.iter().take(20).copied().collect::<Vec<_>>().join(" ");
    let head = head.replace("->", " "); // its > closes nothing
    let after_name = head.split_once("fn ").map_or("", |(_, rest)| rest);
    // Only the names at the first level of the first (...): generics come before it, and
    // a type can hold commas and colons too.
    let (mut depth, mut inside, mut flat) = (0i32, false, String::new());
    for c in after_name.chars() {
        match c {
            '(' if depth == 0 => (depth, inside) = (1, true),
            '(' | '[' | '{' | '<' => depth += 1,
            ')' | ']' | '}' | '>' => depth -= 1,
            c if depth == 1 && inside => flat.push(c),
            _ => {}
        }
        if inside && depth == 0 {
            break;
        }
    }
    let names = patterns().parameter.captures_iter(&flat);
    names.map(|captures| captures[1].to_string()).collect()
}

/// `goal: X` directives, joined; None if there is none.
pub(crate) fn directive_goal(directives: &[String]) -> Option<String> {
    static GOAL: OnceLock<Regex> = OnceLock::new();
    let goal = GOAL.get_or_init(|| {
        Regex::new(r"(?is)^goal\b\s*[:\-\u{2013}\u{2014}]?\s*(.*)$").expect("valid pattern")
    });
    let found: Vec<String> = directives
        .iter()
        .filter_map(|text| goal.captures(text.trim()))
        .map(|captures| captures[1].trim().to_string())
        .filter(|text| !text.is_empty())
        .collect();
    (!found.is_empty()).then(|| found.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    const MAIN: &str = r#"#![allow(dead_code)]
//! Fly a kite.
//! Second line.

mod wind;
use std::sync::Mutex;
use wind::gust;

// daemon: goal: the kite stays up
/// The height.
#[derive(Debug)]
pub struct Kite {
    height: f64,
}

static SPEED: Mutex<f64> = Mutex::new(1.0);

/// Pull the string.
pub(crate) async fn pull(kite: &mut Kite, pairs: Vec<(String, u32)>, mut by: f64) -> bool {
    // TODO: check the wind
    // daemon: never touch the string
    let inner = 3; // daemon: not at the start of a line
    true
}

impl Kite {
    fn fall(&self) {}
}
"#;

    fn project(dir: &TempDir) -> PathBuf {
        let source = dir.path().join("src");
        for folder in ["src/wind", "target/debug", ".hidden", "tests"] {
            std::fs::create_dir_all(dir.path().join(folder)).unwrap();
        }
        std::fs::write(source.join("main.rs"), MAIN).unwrap();
        std::fs::write(source.join("wind/mod.rs"), "pub mod gust;\n").unwrap();
        std::fs::write(source.join("wind/gust.rs"), "// daemon: gusts are fine\n").unwrap();
        std::fs::write(source.join("big.rs"), "// x\n".repeat(100)).unwrap();
        std::fs::write(dir.path().join("target/debug/out.rs"), "").unwrap();
        std::fs::write(dir.path().join(".hidden/no.rs"), "").unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"kite\"\n[package.metadata.samantha]\nfocus = \"height\"\n[x]\ny = 1\n",
        )
        .unwrap();
        source.join("main.rs")
    }

    #[test]
    fn inventory_follows_modules_and_reads_comments() {
        let dir = TempDir::new();
        let found = read_source(&project(&dir), dir.path());
        assert_eq!(found["entry"], "src/main.rs");
        let files: Vec<_> = found["files"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        assert_eq!(
            files,
            [
                "src/main.rs",
                "src/wind/mod.rs",
                "src/wind/gust.rs",
                "src/big.rs",
                "Cargo.toml"
            ]
        );
        assert_eq!(
            found["directives"],
            json!([
                "goal: the kite stays up",
                "never touch the string",
                "gusts are fine"
            ])
        );
        assert_eq!(found["notes"], json!(["    // TODO: check the wind"]));
        assert_eq!(found["config"], json!({"focus": "\"height\""}));
        let main = &found["files"]["src/main.rs"];
        assert_eq!(main["docstring"], "Fly a kite.\nSecond line.");
        assert_eq!(
            main["imports"],
            json!(["wind", "std::sync::Mutex", "wind::gust"])
        );
        assert_eq!(
            main["outline"],
            json!([
                {"kind": "mod", "line": 5, "name": "wind"},
                {"docstring": "The height.", "kind": "struct", "line": 12, "name": "Kite"},
                {"declaration": "static SPEED: Mutex<f64> = Mutex::new(1.0);",
                 "kind": "static", "line": 16, "name": "SPEED"},
                {"docstring": "Pull the string.", "kind": "function", "line": 19,
                 "name": "pull", "parameters": ["kite", "pairs", "by"]},
                {"kind": "impl", "line": 26, "name": "Kite"},
            ])
        );
    }

    #[test]
    fn parameters_are_the_names_of_the_first_level() {
        let names = |line: &str| parameters(&[line]);
        assert_eq!(
            names("pub fn run<T: Fn(A, B) -> C>(self: &Self, work: T, (a, b): (u8, u8)) {"),
            ["self", "work"]
        );
        assert_eq!(names("fn none() -> Vec<u8> {"), [""; 0]);
    }

    #[test]
    fn the_budget_cuts_and_reports_files() {
        let dir = TempDir::new();
        let found = read_within(&project(&dir), dir.path(), MAIN.len() + 5);
        assert_eq!(found["files"]["src/wind/mod.rs"]["text"], "pub m");
        assert_eq!(
            found["truncated"],
            json!([
                "src/wind/mod.rs",
                "src/wind/gust.rs",
                "src/big.rs",
                "Cargo.toml"
            ])
        );
    }

    #[test]
    fn a_goal_directive_is_the_goal() {
        let goal = |texts: &[&str]| {
            directive_goal(
                &texts
                    .iter()
                    .map(|text| text.to_string())
                    .collect::<Vec<_>>(),
            )
        };
        assert_eq!(
            goal(&["goal: win", "x is fair game"]).as_deref(),
            Some("win")
        );
        assert_eq!(
            goal(&["Goal - win", "goal: fast"]).as_deref(),
            Some("win; fast")
        );
        assert_eq!(goal(&["goals are good", "goal:"]), None);
    }

    #[test]
    fn help_strings_are_found() {
        let dir = TempDir::new();
        let path = dir.path().join("cli.rs");
        std::fs::write(&path, "#[arg(long, help = \"how \\\"fast\\\"\")]\nx: u8,\n").unwrap();
        let found = read_source(&path, dir.path());
        assert_eq!(
            found["files"]["cli.rs"]["help_strings"],
            json!(["how \\\"fast\\\""])
        );
    }
}
