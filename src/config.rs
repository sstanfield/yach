//! What the user can configure, and where yach keeps files.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::DirBuilder;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// The agent that yach knows without a configuration.
const GOOSE: (&str, &[&str]) = ("goose", &["goose", "acp"]);

/// The configuration file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// The name of the agent to run when the user names none.
    pub agent: String,
    /// Names, and the commands with their arguments. Never empty ones.
    pub agents: BTreeMap<String, Vec<String>>,
    /// Edit prompts as vi does.
    pub vi: bool,
    /// Show what the model thinks.
    pub thinking: bool,
}

impl Default for Config {
    fn default() -> Self {
        let (name, command) = GOOSE;
        let command = command.iter().map(|s| s.to_string()).collect();
        Self {
            agent: name.into(),
            agents: BTreeMap::from([(name.into(), command)]),
            vi: false,
            thinking: true,
        }
    }
}

/// What is wrong in a configuration file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub line: usize,
    pub message: String,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    /// Read the file, defaults if there is none. The error is for the user.
    pub fn load(path: &Path) -> Result<Self, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text).map_err(|e| format!("{}, {e}", path.display())),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(format!("cannot read {}: {err}", path.display())),
        }
    }

    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let value: Value = serde_json::from_str(text).map_err(|err| {
            // Its message ends with the place.
            let message = err.to_string();
            let what = message.split(" at line ").next().unwrap_or_default();
            ConfigError {
                line: err.line().max(1),
                message: format!("this is not JSON: {what}"),
            }
        })?;
        let keys = keys(text);
        let error = |path: &[&str], message: String| {
            let key = keys.iter().find(|key| key.path == path);
            ConfigError {
                line: key.map_or(1, |key| key.line),
                message,
            }
        };
        let Value::Object(fields) = &value else {
            return Err(error(&[], "the file must be an object, {…}".into()));
        };
        // JSON lets the last one win, without a word.
        for (at, key) in keys.iter().enumerate() {
            if keys.iter().take(at).any(|k| k.path == key.path) {
                let name = key.path.last().map_or("", String::as_str);
                return Err(ConfigError {
                    line: key.line,
                    message: format!("{name:?} is there twice"),
                });
            }
        }

        let mut config = Self::default();
        for (key, value) in fields {
            let wrong = |what: &str| error(&[key], format!("{key:?} must be {what}"));
            match key.as_str() {
                "agent" => {
                    let name = value
                        .as_str()
                        .ok_or_else(|| wrong("the name of an agent"))?;
                    config.agent = name.into();
                }
                "agents" => {
                    let agents = value.as_object();
                    let agents = agents.ok_or_else(|| wrong("an object with names of agents"))?;
                    for (name, command) in agents {
                        let command = words(command).ok_or_else(|| {
                            let text = "must be a program and its arguments, for example";
                            let text = format!("{name:?} {text} [\"goose\", \"acp\"]");
                            error(&[key, name], text)
                        })?;
                        config.agents.insert(name.clone(), command);
                    }
                }
                "editor" => {
                    config.vi = match value.as_str() {
                        Some("vi") => true,
                        Some("emacs") => false,
                        _ => return Err(wrong("\"emacs\" or \"vi\"")),
                    }
                }
                "thinking" => {
                    config.thinking = value.as_bool().ok_or_else(|| wrong("true or false"))?;
                }
                _ => {
                    let text = "is not known, there are \"agent\", \"agents\", \"editor\" and \
                                \"thinking\"";
                    return Err(error(&[key], format!("{key:?} {text}")));
                }
            }
        }
        if let Err(message) = config.command(&config.agent) {
            return Err(error(&["agent"], message));
        }
        Ok(config)
    }

    /// The command of an agent. The error says which ones there are.
    pub fn command(&self, name: &str) -> Result<&[String], String> {
        let command = self.agents.get(name).map(Vec::as_slice);
        command.ok_or_else(|| {
            let names: Vec<&str> = self.agents.keys().map(String::as_str).collect();
            let names = names.join(", ");
            format!("there is no agent {name:?}, \"agents\" has: {names}")
        })
    }
}

/// A list of strings that is not empty, and names a program.
fn words(value: &Value) -> Option<Vec<String>> {
    let words = value.as_array()?.iter();
    let words: Vec<String> = words
        .map(|word| word.as_str().map(str::to_string))
        .collect::<Option<_>>()?;
    words
        .first()
        .is_some_and(|w| !w.is_empty())
        .then_some(words)
}

/// A key and the line it is in.
#[derive(Debug, PartialEq, Eq)]
struct Key {
    /// The keys around it, and the key itself.
    path: Vec<String>,
    line: usize,
}

/// All keys of a text that is JSON, in order. `serde_json` does not tell where they
/// are. Those in arrays are left out.
fn keys(text: &str) -> Vec<Key> {
    let mut out = Vec::new();
    // The key that each open object or array is the value of.
    let mut open: Vec<Option<String>> = Vec::new();
    let mut last: Option<String> = None;
    let mut line = 1;
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let mut len = c.len_utf8();
        match c {
            '\n' => line += 1,
            '{' => open.push(last.take()),
            '[' => {
                last = None;
                open.push(None);
            }
            '}' | ']' => {
                open.pop();
                last = None;
            }
            ',' => last = None,
            '"' => {
                let mut escaped = false;
                let end = rest.char_indices().skip(1).find(|(_, c)| {
                    let is_end = *c == '"' && !escaped;
                    escaped = *c == '\\' && !escaped;
                    is_end
                });
                len = end.map_or(rest.len(), |(at, _)| at + 1);
                let (string, after) = rest.split_at_checked(len).unwrap_or((rest, ""));
                if after.trim_start().starts_with(':') {
                    let key: String = serde_json::from_str(string).unwrap_or_default();
                    // The first one has no key.
                    let around = open.iter().skip(1).cloned().collect::<Option<Vec<_>>>();
                    if let Some(mut path) = around {
                        path.push(key.clone());
                        out.push(Key { path, line });
                    }
                    last = Some(key);
                }
            }
            _ => {}
        }
        rest = rest.get(len..).unwrap_or_default();
    }
    out
}

/// The configuration file. `None` without a home directory.
pub fn config_file() -> Option<PathBuf> {
    let dir = dir_for("XDG_CONFIG_HOME", ".config")?;
    Some(dir.join("config.json"))
}

/// The directory for the history, logs and rescued transcripts. `None` without a
/// home directory.
pub fn state_dir() -> Option<PathBuf> {
    dir_for("XDG_STATE_HOME", ".local/state")
}

fn dir_for(variable: &str, default: &str) -> Option<PathBuf> {
    let xdg = std::env::var_os(variable).map(PathBuf::from);
    our_dir(xdg, std::env::home_dir(), default)
}

fn our_dir(xdg: Option<PathBuf>, home: Option<PathBuf>, default: &str) -> Option<PathBuf> {
    // The specification says to ignore relative ones.
    let base = xdg.filter(|dir| dir.is_absolute());
    let base = base.or_else(|| Some(home.filter(|h| h.is_absolute())?.join(default)));
    Some(base?.join("yach"))
}

/// Make a directory that only the user can read, if it is not there.
pub fn make_private_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn where_files_go() {
        let dir = |xdg: Option<&str>, home: Option<&str>| {
            let dir = our_dir(xdg.map(PathBuf::from), home.map(PathBuf::from), ".x/y");
            dir.map(|dir| dir.display().to_string())
        };
        assert_eq!(dir(Some("/x"), Some("/h")).as_deref(), Some("/x/yach"));
        let home = Some("/h/.x/y/yach".to_string());
        assert_eq!(dir(Some("x"), Some("/h")), home);
        assert_eq!(dir(None, Some("/h")), home);
        assert_eq!(dir(Some(""), None), None);
    }

    #[test]
    fn a_configuration() {
        assert_eq!(Config::parse("{}"), Ok(Config::default()));
        let text = r#"{
            "agent": "other", "editor": "vi", "thinking": false,
            "agents": { "other": ["env", "A={\"b\": 1}", "x"] }
        }"#;
        let config = Config::parse(text).unwrap();
        assert!(config.vi && !config.thinking);
        assert_eq!(config.command("other").unwrap()[1], "A={\"b\": 1}");
        // Still there, and can be another one.
        assert_eq!(config.command("goose").unwrap(), ["goose", "acp"]);
        let config = Config::parse(r#"{"agents": {"goose": ["g"]}}"#).unwrap();
        assert_eq!(config.command("goose").unwrap(), ["g"]);
        assert!(config.command("x").unwrap_err().contains("goose"));
    }

    /// The exit condition of milestone 4: line and key.
    #[test]
    fn errors_name_the_line_and_the_key() {
        for (text, line, part) in [
            ("", 1, "not JSON"),
            ("{\n\"agent\": \"goose\",\n}", 3, "not JSON"),
            ("[]", 1, "object"),
            ("{\n\n\"edtor\": 1}", 3, "\"edtor\" is not known"),
            ("{\"a\\u0067ent\":\n 1}", 1, "\"agent\" must be"),
            ("{\n\"agent\": \"x\"}", 2, "no agent \"x\""),
            (
                "{\"agents\": {},\n\"editor\": \"nano\"}",
                2,
                "\"editor\" must be",
            ),
            ("{\n\"thinking\": \"off\"}", 2, "\"thinking\" must be"),
            ("{\n\"agents\": []}", 2, "\"agents\" must be"),
            (
                "{\"agents\": {\n\"a\": [\"x\"],\n\"b\": []}}",
                3,
                "\"b\" must be",
            ),
            ("{\"agents\": {\n\"a\": [\"\"]}}", 2, "\"a\" must be"),
            ("{\"agents\": {\n\"a\": [\"x\", 1]}}", 2, "\"a\" must be"),
            ("{\"agents\": {\n\"a\": \"x y\"}}", 2, "\"a\" must be"),
            // The same key in two places is found in the right one.
            (
                "{\"agents\": {\"editor\": [\"x\"]},\n\"editor\": 1}",
                2,
                "\"editor\" must",
            ),
            ("{\"editor\": \"vi\",\n\"editor\": \"emacs\"}", 2, "twice"),
        ] {
            let error = Config::parse(text).unwrap_err();
            assert_eq!(error.line, line, "{text}: {error}");
            assert!(error.message.contains(part), "{text}: {error}");
        }
    }
}
