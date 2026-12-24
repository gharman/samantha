//! Settings from the environment and from `.env` files.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;

use crate::identity::resolve;
use crate::util::{repr, short_number};

// Each act-planning round is a full model call over the live inventory; an
// unbounded default would let one chat message run up cost and latency.
pub(crate) const DEFAULT_ACT_MAX_ROUNDS: i64 = 12;
// One autonomous act turn per series per this many seconds.
pub(crate) const DEFAULT_AUTONOMY_DWELL: f64 = 600.0;
pub(crate) const MIN_AUTONOMY_DWELL: f64 = 30.0;
// One act turn on miss or slack lines per this many seconds.
pub(crate) const DEFAULT_TRIGGER_DWELL: f64 = 15.0;
pub(crate) const MIN_TRIGGER_DWELL: f64 = 10.0;
pub(crate) const DEFAULT_MODEL: &str = "gpt-5.6-terra";
pub(crate) const DEFAULT_BASE_URL: &str = "https://api.openai.com";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Off,
    Observe,
    Advise,
    Act,
}

impl Mode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Observe => "observe",
            Mode::Advise => "advise",
            Mode::Act => "act",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Config {
    pub mode: Mode,
    pub goal: Option<String>,
    pub model: String,
    pub base_url: String,
    pub api_key: Option<String>,
    /// Where the key came from, for the startup line.
    pub key_source: String,
    pub state_dir: Option<String>,
    pub max_wakes_per_hour: i64,
    pub token_budget_per_day: i64,
    pub flag_budget: i64,
    pub llm_timeout: f64,
    pub act_max_rounds: i64,
    /// `SAMANTHA_AUTONOMY=goal`: in act mode, a goal gap also gets one act turn.
    pub goal_autonomy: bool,
    pub autonomy_dwell: f64,
    /// Miss lines: a program output line that matches is a miss against the goal.
    pub autonomy_trigger: Option<String>,
    pub trigger_dwell: f64,
    /// Slack lines: a line that matches says the goal is met with room to spare.
    pub autonomy_slack: Option<String>,
    pub log_level: String,
    pub warnings: Vec<String>,
}

type Lookup<'a> = &'a dyn Fn(&str) -> Option<String>;

impl Config {
    /// Settings for this process and a project root.
    pub(crate) fn load(root: &Path) -> Self {
        let cwd = std::env::current_dir().unwrap_or_default();
        Self::resolve(&|key| std::env::var(key).ok(), root, &cwd)
    }

    /// The environment wins over `.env` in the root, which wins over `.env` in the
    /// working directory. Nothing from a `.env` file reaches the host environment.
    pub(crate) fn resolve(environment: Lookup, root: &Path, cwd: &Path) -> Self {
        let files = dotenv_files(root, cwd);
        let mut dotenv = HashMap::new();
        for path in files.iter().rev() {
            dotenv.extend(read_dotenv(path));
        }
        let env = |key: &str| environment(key).or_else(|| dotenv.get(key).cloned());
        let mut warnings = Vec::new();
        let mut number = |key: &str, default: f64, whole: bool| -> f64 {
            let raw = env(key).unwrap_or_default().trim().to_string();
            if raw.is_empty() {
                return default;
            }
            let parsed = if whole {
                raw.parse::<i64>().ok().map(|value| value as f64)
            } else {
                raw.parse::<f64>().ok()
            };
            parsed.unwrap_or_else(|| {
                warnings.push(format!(
                    "ignoring {key}={}: expected a number; using {}",
                    repr(&raw),
                    short_number(default)
                ));
                default
            })
        };
        let max_wakes_per_hour = number("SAMANTHA_MAX_WAKES_PER_HOUR", 0.0, true) as i64;
        let token_budget_per_day = number("SAMANTHA_TOKEN_BUDGET_PER_DAY", 0.0, true) as i64;
        let flag_budget = number("SAMANTHA_FLAG_BUDGET", 0.0, true) as i64;
        let llm_timeout = number("SAMANTHA_LLM_TIMEOUT", 0.0, false);
        let act_max_rounds = number(
            "SAMANTHA_ACT_MAX_ROUNDS",
            DEFAULT_ACT_MAX_ROUNDS as f64,
            true,
        ) as i64;
        let mut autonomy_dwell = number("SAMANTHA_AUTONOMY_DWELL", DEFAULT_AUTONOMY_DWELL, false);
        let mut trigger_dwell = number(
            "SAMANTHA_AUTONOMY_TRIGGER_DWELL",
            DEFAULT_TRIGGER_DWELL,
            false,
        );

        let mode = match env("SAMANTHA").as_deref() {
            Some("off") => Mode::Off,
            Some("observe") => Mode::Observe,
            Some("act") => Mode::Act,
            _ => Mode::Advise,
        };
        let autonomy = env("SAMANTHA_AUTONOMY")
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let goal_autonomy = autonomy == "goal";
        if !matches!(autonomy.as_str(), "" | "off" | "goal") {
            warnings.push(format!(
                "SAMANTHA_AUTONOMY={} is not 'off' or 'goal'; using 'off'",
                repr(&autonomy)
            ));
        }
        for (name, value, floor) in [
            (
                "SAMANTHA_AUTONOMY_DWELL",
                &mut autonomy_dwell,
                MIN_AUTONOMY_DWELL,
            ),
            (
                "SAMANTHA_AUTONOMY_TRIGGER_DWELL",
                &mut trigger_dwell,
                MIN_TRIGGER_DWELL,
            ),
        ] {
            // NaN is not a dwell either.
            if value.is_nan() || *value < floor {
                warnings.push(format!(
                    "{name}={} is below {floor} seconds; using {floor}",
                    short_number(*value)
                ));
                *value = floor;
            }
        }
        let mut pattern = |name: &str| -> Option<String> {
            let text = env(name).unwrap_or_default().trim().to_string();
            if text.is_empty() {
                return None;
            }
            if let Err(error) = Regex::new(&text) {
                let detail = error.to_string();
                let detail = detail.lines().last().unwrap_or_default();
                warnings.push(format!(
                    "{name}={} is not a valid regular expression ({}); ignoring it",
                    repr(&text),
                    detail.trim_start_matches("error: ")
                ));
                return None;
            }
            if !(mode == Mode::Act && goal_autonomy) {
                warnings.push(format!(
                    "{name} needs SAMANTHA=act and SAMANTHA_AUTONOMY=goal; ignoring it"
                ));
                return None;
            }
            Some(text)
        };
        let autonomy_trigger = pattern("SAMANTHA_AUTONOMY_TRIGGER");
        let autonomy_slack = pattern("SAMANTHA_AUTONOMY_SLACK");

        let key_source = if environment("OPENAI_API_KEY").is_some() {
            None
        } else {
            files
                .iter()
                .find(|path| read_dotenv(path).contains_key("OPENAI_API_KEY"))
        };
        Self {
            mode,
            goal: env("SAMANTHA_GOAL").filter(|goal| !goal.is_empty()),
            model: env("SAMANTHA_MODEL").unwrap_or_else(|| DEFAULT_MODEL.into()),
            base_url: env("SAMANTHA_BASE_URL").unwrap_or_else(|| DEFAULT_BASE_URL.into()),
            api_key: env("OPENAI_API_KEY").filter(|key| !key.is_empty()),
            key_source: key_source
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "process environment".into()),
            state_dir: env("SAMANTHA_STATE_DIR").filter(|path| !path.is_empty()),
            max_wakes_per_hour,
            token_budget_per_day,
            flag_budget,
            llm_timeout,
            act_max_rounds,
            goal_autonomy,
            autonomy_dwell,
            autonomy_trigger,
            trigger_dwell,
            autonomy_slack,
            log_level: if truthy(env("SAMANTHA_QUIET").as_deref()) {
                "OFF".into()
            } else {
                env("SAMANTHA_LOG_LEVEL")
                    .unwrap_or_else(|| "INFO".into())
                    .to_uppercase()
            },
            warnings,
        }
    }

    /// Goal autonomy has an effect only in act mode.
    pub(crate) fn autonomous(&self) -> bool {
        self.mode == Mode::Act && self.goal_autonomy
    }
}

pub(crate) fn truthy(value: Option<&str>) -> bool {
    matches!(
        value.map(|text| text.trim().to_lowercase()).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

/// The `.env` files that apply, most important first. Parent folders are not searched.
fn dotenv_files(root: &Path, cwd: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    for folder in [root, cwd] {
        let path = resolve(folder).join(".env");
        if path.is_file() && !found.contains(&path) {
            found.push(path);
        }
    }
    found
}

fn read_dotenv(path: &Path) -> HashMap<String, String> {
    let mut values = HashMap::new();
    for raw in crate::state::read_text(path).lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        // Only Samantha's own settings and the OpenAI key may come from .env.
        if key == "OPENAI_API_KEY" || key.starts_with("SAMANTHA") {
            values.insert(key.to_string(), dotenv_value(value));
        }
    }
    values
}

fn dotenv_value(raw: &str) -> String {
    static COMMENT: OnceLock<Regex> = OnceLock::new();
    let value = raw.trim();
    if let Some(quote @ ('\'' | '"')) = value.chars().next() {
        let inner = &value[1..];
        return inner[..inner.find(quote).unwrap_or(inner.len())].to_string();
    }
    let comment = COMMENT.get_or_init(|| Regex::new(r"\s+#").expect("valid pattern"));
    let kept = comment.splitn(value, 2).next().unwrap_or_default();
    kept.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    fn config(settings: &[(&str, &str)], root: &Path, cwd: &Path) -> Config {
        let map: HashMap<String, String> = settings
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Config::resolve(&|key| map.get(key).cloned(), root, cwd)
    }

    fn plain(settings: &[(&str, &str)]) -> Config {
        let dir = TempDir::new();
        config(settings, dir.path(), dir.path())
    }

    #[test]
    fn defaults() {
        let found = plain(&[]);
        assert_eq!(found.mode, Mode::Advise);
        assert_eq!(found.model, "gpt-5.6-terra");
        assert_eq!((found.act_max_rounds, found.autonomy_dwell), (12, 600.0));
        assert_eq!((found.max_wakes_per_hour, found.flag_budget), (0, 0));
        assert!(!found.goal_autonomy && found.api_key.is_none());
        assert!(found.warnings.is_empty());
        assert_eq!(plain(&[("SAMANTHA", "nonsense")]).mode, Mode::Advise);
    }

    #[test]
    fn dotenv_rules() {
        let (root, cwd) = (TempDir::new(), TempDir::new());
        std::fs::write(
            root.path().join(".env"),
            "# x\nexport OPENAI_API_KEY=sk-root  # note\nDATABASE_URL=no\nSAMANTHA_GOAL='a # b' # c\n",
        )
        .unwrap();
        std::fs::write(
            cwd.path().join(".env"),
            "OPENAI_API_KEY=sk-cwd\nSAMANTHA_MODEL=from-cwd\nSAMANTHA_LLM_TIMEOUT=\n",
        )
        .unwrap();
        let found = config(&[], root.path(), cwd.path());
        assert_eq!(found.api_key.as_deref(), Some("sk-root"), "the root wins");
        assert_eq!(found.goal.as_deref(), Some("a # b"));
        assert_eq!(found.model, "from-cwd");
        assert_eq!(found.llm_timeout, 0.0);
        assert!(found.key_source.ends_with(".env"));
        assert!(found
            .key_source
            .starts_with(resolve(root.path()).to_str().unwrap()));
        assert!(!read_dotenv(&root.path().join(".env")).contains_key("DATABASE_URL"));

        let found = config(&[("OPENAI_API_KEY", "sk-env")], root.path(), cwd.path());
        assert_eq!(
            found.api_key.as_deref(),
            Some("sk-env"),
            "the environment wins"
        );
        assert_eq!(found.key_source, "process environment");

        let nested = root.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        let found = config(&[], &nested, &nested);
        assert!(found.api_key.is_none(), "parents are not searched");
    }

    #[test]
    fn malformed_numbers_fall_back_with_a_warning() {
        let found = plain(&[
            ("SAMANTHA_ACT_MAX_ROUNDS", "many"),
            ("SAMANTHA_FLAG_BUDGET", "1.5"),
        ]);
        assert_eq!((found.act_max_rounds, found.flag_budget), (12, 0));
        assert!(found.warnings.contains(
            &"ignoring SAMANTHA_ACT_MAX_ROUNDS='many': expected a number; using 12".to_string()
        ));
        assert_eq!(found.warnings.len(), 2);
    }

    #[test]
    fn autonomy_is_validated_and_has_floors() {
        let act = [("SAMANTHA", "act"), ("SAMANTHA_AUTONOMY", " Goal ")];
        assert!(plain(&act).autonomous());
        assert!(!plain(&act[1..]).autonomous(), "advise mode");
        let found = plain(&[
            ("SAMANTHA_AUTONOMY", "yes"),
            ("SAMANTHA_AUTONOMY_DWELL", "5"),
            ("SAMANTHA_AUTONOMY_TRIGGER_DWELL", "1"),
        ]);
        assert!(!found.goal_autonomy);
        assert_eq!((found.autonomy_dwell, found.trigger_dwell), (30.0, 10.0));
        assert_eq!(
            found.warnings,
            [
                "SAMANTHA_AUTONOMY='yes' is not 'off' or 'goal'; using 'off'",
                "SAMANTHA_AUTONOMY_DWELL=5 is below 30 seconds; using 30",
                "SAMANTHA_AUTONOMY_TRIGGER_DWELL=1 is below 10 seconds; using 10",
            ]
        );
    }

    #[test]
    fn line_patterns_are_validated_and_need_goal_autonomy() {
        let act = ("SAMANTHA", "act");
        let goal = ("SAMANTHA_AUTONOMY", "goal");
        let trigger = ("SAMANTHA_AUTONOMY_TRIGGER", r"^too hard\b");
        let found = plain(&[act, goal, trigger, ("SAMANTHA_AUTONOMY_SLACK", "(")]);
        assert_eq!(found.autonomy_trigger.as_deref(), Some(r"^too hard\b"));
        assert_eq!(found.autonomy_slack, None);
        assert!(found.warnings[0].starts_with(
            "SAMANTHA_AUTONOMY_SLACK='(' is not a valid regular expression (unclosed group"
        ));
        let found = plain(&[act, trigger]);
        assert_eq!(found.autonomy_trigger, None);
        assert_eq!(
            found.warnings,
            ["SAMANTHA_AUTONOMY_TRIGGER needs SAMANTHA=act and SAMANTHA_AUTONOMY=goal; ignoring it"]
        );
    }

    #[test]
    fn quiet_turns_the_terminal_lines_off() {
        assert_eq!(plain(&[("SAMANTHA_QUIET", "1")]).log_level, "OFF");
        assert_eq!(
            plain(&[("SAMANTHA_LOG_LEVEL", "warning")]).log_level,
            "WARNING"
        );
    }
}
