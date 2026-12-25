//! Skills: files with instructions for a kind of work, shared with other agents. The model
//! gets a list, and reads the one that it needs. <https://agentskills.io/specification>

use std::fs::{self, File};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

/// Where they are in a project, and in the home directory.
pub const DIR: &str = ".agents/skills";

const FILE: &str = "SKILL.md";

/// What is read of a file: only its start has what the list needs.
const MAX_START: u64 = 16 * 1024;

/// The most of a file that the user asks for.
const MAX_TEXT: u64 = 64 * 1024;

/// The longest description, as the specification has it.
const MAX_DESCRIPTION: usize = 1024;

/// The most of a list. All of it is in every request.
const MAX_LIST: usize = 16 * 1024;

/// The longest description in what the user sees, in characters.
const MAX_SHOWN: usize = 240;

/// A file with a skill, in one of the directories.
struct Found {
    dir: PathBuf,
    path: PathBuf,
    /// Without links.
    real: PathBuf,
    name: String,
    description: String,
    fate: Fate,
}

/// What became of it.
enum Fate {
    /// The model has it in its list.
    Listed,
    /// It says that only the user starts it.
    ForUser,
    /// There by a link, as many have it for more than one agent. This is the one that counts.
    Again(PathBuf),
    /// The list was full.
    LeftOut,
    Bad(String),
}

impl Found {
    /// What the model gets.
    fn line(&self) -> String {
        let (name, path) = (&self.name, self.path.display());
        format!("- {name}: {} ({path})\n", self.description)
    }
}

/// Why a file must not be read, for those of a project.
pub type WhyNot<'a> = &'a dyn Fn(&Path) -> Option<String>;

/// The skills in these directories, in the order of the list.
fn find(dirs: &[PathBuf], why_not: WhyNot) -> Vec<Found> {
    let mut all: Vec<Found> = Vec::new();
    let mut size = 0;
    let paths = dirs
        .iter()
        .flat_map(|dir| files(dir).into_iter().map(move |path| (dir, path)));
    for (dir, path) in paths {
        let name = path.parent().and_then(Path::file_name).unwrap_or_default();
        let mut found = Found {
            dir: dir.clone(),
            real: path.canonicalize().unwrap_or_else(|_| path.clone()),
            name: name.to_string_lossy().into(),
            description: String::new(),
            fate: Fate::Listed,
            path,
        };
        if let Some(first) = all.iter().find(|other| other.real == found.real) {
            found.fate = Fate::Again(first.path.clone());
            all.push(found);
            continue;
        }
        let skill = match why_not(&found.path) {
            Some(why) => Err(why),
            None => start(&found.path).map_err(|err| err.to_string()),
        };
        match skill.and_then(|text| parse(&text)) {
            Ok(skill) => {
                found.name = skill.name.unwrap_or(found.name);
                found.description = skill.description;
                if skill.is_for_user {
                    found.fate = Fate::ForUser;
                } else if size + found.line().len() > MAX_LIST {
                    found.fate = Fate::LeftOut;
                } else {
                    size += found.line().len();
                }
            }
            Err(why) => found.fate = Fate::Bad(why),
        }
        all.push(found);
    }
    all
}

/// The list of the skills in these directories, nothing if there are none, and what the user
/// should know about it.
pub fn list(dirs: &[PathBuf], why_not: WhyNot) -> (String, Vec<String>) {
    let mut out = String::new();
    let mut warnings = Vec::new();
    let mut left_out = 0;
    for found in find(dirs, why_not) {
        match &found.fate {
            Fate::Listed => out.push_str(&found.line()),
            Fate::ForUser | Fate::Again(_) => {}
            Fate::LeftOut => left_out += 1,
            Fate::Bad(why) => {
                let path = found.path.display();
                warnings.push(format!("the skill {path} is not used: {why}"));
            }
        }
    }
    if left_out > 0 {
        warnings.push(format!(
            "there are too many skills, the model does not know about {left_out} of them. \
             /skills shows which"
        ));
    }
    if !out.is_empty() {
        out.insert_str(
            0,
            "\nSkills are instructions for a kind of work. Before you do such work read the file \
             of the skill and follow it. Paths in it start at its directory.\n",
        );
    }
    (out, warnings)
}

/// What the user sees of the skills in these directories: where they come from, and which of
/// them the model has. `is_known` says whether it was told this line of the list.
pub fn describe(
    what: &str,
    dirs: &[PathBuf],
    why_not: WhyNot,
    is_known: impl Fn(&str) -> bool,
) -> String {
    let mut out = String::new();
    let mut last = None;
    for found in find(dirs, why_not) {
        if last.as_ref() != Some(&found.dir) {
            let gap = if out.is_empty() { "" } else { "\n" };
            out.push_str(&format!("{gap}{what}, in {}:\n\n", short(&found.dir)));
            last = Some(found.dir.clone());
        }
        out.push_str(&format!("- **{}**", found.name));
        if !found.description.is_empty() {
            let mut rest = found.description.chars();
            let text: String = rest.by_ref().take(MAX_SHOWN).collect();
            let more = if rest.next().is_some() { "…" } else { "" };
            out.push_str(&format!(": {text}{more}"));
        }
        out.push('\n');
        let file = found.path.strip_prefix(&found.dir).unwrap_or(&found.path);
        let mut notes = vec![file.display().to_string()];
        if found.path.parent().is_some_and(Path::is_symlink) || found.path.is_symlink() {
            notes.push(format!("a link to {}", short(&found.real)));
        }
        notes.extend(match &found.fate {
            Fate::Listed if is_known(found.line().trim_end()) => None,
            Fate::Listed => Some("new or changed, the model knows it after /new".into()),
            Fate::ForUser => Some("not in the list of the model, /skill NAME uses it".into()),
            Fate::Again(first) => Some(format!("the same as {}", short(first))),
            Fate::LeftOut => {
                Some("not in the list of the model, there are too many. /skill NAME uses it".into())
            }
            Fate::Bad(why) => Some(format!("not used: {why}")),
        });
        out.push_str(&format!("  {}\n", notes.join("; ")));
    }
    out
}

/// The file of the skill with this name, in the first directory that has one. The error is for
/// the user.
pub fn named(name: &str, dirs: &[PathBuf], why_not: WhyNot) -> Result<PathBuf, String> {
    let mut all = find(dirs, why_not);
    all.retain(|found| !matches!(found.fate, Fate::Again(_)));
    let is_good = |found: &&Found| !matches!(found.fate, Fate::Bad(_));
    let mut named = all.iter().filter(|found| found.name == name);
    if let Some(found) = named.clone().find(is_good) {
        return Ok(found.path.clone());
    }
    if let Some(Fate::Bad(why)) = named.next().map(|found| &found.fate) {
        return Err(format!("the skill {name} is not used: {why}"));
    }
    let names: Vec<_> = all
        .iter()
        .filter(is_good)
        .map(|f| f.name.as_str())
        .collect();
    Err(match names.is_empty() {
        true => "there are no skills, /skills says where they can be".into(),
        false => format!("there is no skill {name:?}, only: {}", names.join(", ")),
    })
}

/// All of a skill, for who has asked for it.
pub fn text(path: &Path) -> Result<String, String> {
    let failed = |err: io::Error| format!("cannot read {}: {err}", path.display());
    let is_file = fs::metadata(path).map_err(failed)?.is_file();
    let mut text = Vec::new();
    if is_file {
        let file = File::open(path).map_err(failed)?;
        file.take(MAX_TEXT + 1)
            .read_to_end(&mut text)
            .map_err(failed)?;
    }
    if !is_file || text.len() as u64 > MAX_TEXT {
        let most = MAX_TEXT >> 10;
        return Err(format!(
            "{} is no file of at most {most} KiB",
            path.display()
        ));
    }
    Ok(String::from_utf8_lossy(&text).into_owned())
}

/// Where skills really are, since some are there by a link: the directory of each and its
/// file. Only for the user's own ones, a project could open anything with a link.
pub fn real_places(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut all = Vec::new();
    for found in find(dirs, &|_| None) {
        if !matches!(found.fate, Fate::Bad(_)) {
            let dir = found.path.parent().and_then(|dir| dir.canonicalize().ok());
            all.extend(dir);
            all.push(found.real);
        }
    }
    all
}

/// A path as the user writes it.
fn short(path: &Path) -> String {
    let home = std::env::home_dir().unwrap_or_default();
    match path.strip_prefix(&home) {
        Ok(rest) if !home.as_os_str().is_empty() => format!("~/{}", rest.display()),
        _ => path.display().to_string(),
    }
}

/// The files of the skills in a directory, sorted: the list must be the same each time.
fn files(dir: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    let files = entries.map(|entry| entry.path().join(FILE));
    let mut files: Vec<_> = files
        .filter(|file| file.symlink_metadata().is_ok())
        .collect();
    files.sort();
    files
}

fn start(path: &Path) -> io::Result<String> {
    // A pipe would block for ever.
    if !fs::metadata(path)?.is_file() {
        return Err(io::Error::other("it is no file"));
    }
    let mut text = Vec::new();
    File::open(path)?.take(MAX_START).read_to_end(&mut text)?;
    Ok(String::from_utf8_lossy(&text).into_owned())
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Skill {
    /// The one of its directory if there is none.
    name: Option<String>,
    description: String,
    /// It says that only the user starts it.
    is_for_user: bool,
}

/// The fields that we need from the start of the file. This is YAML, but many files are not
/// quite right, so this takes whatever has a meaning: a line for each key, and what is
/// further right belongs to it.
fn parse(text: &str) -> Result<Skill, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return Err("it does not start with ---".into());
    }
    let mut fields: Vec<(&str, Vec<&str>)> = Vec::new();
    let mut is_closed = false;
    for line in lines {
        if line.trim_end() == "---" {
            is_closed = true;
            break;
        }
        let is_inside = line.starts_with([' ', '\t']) || line.trim().is_empty();
        match line.split_once(':') {
            Some((key, value)) if !is_inside => fields.push((key.trim(), vec![value])),
            _ => fields
                .iter_mut()
                .last()
                .into_iter()
                .for_each(|f| f.1.push(line)),
        }
    }
    if !is_closed {
        return Err("the --- after its description is missing".into());
    }
    let field = |name: &str| {
        let (_, parts) = fields.iter().find(|(key, _)| *key == name)?;
        Some(value(parts)).filter(|value| !value.is_empty())
    };
    let mut description = field("description").ok_or("it has no description")?;
    if description.len() > MAX_DESCRIPTION {
        description.truncate(description.floor_char_boundary(MAX_DESCRIPTION));
    }
    Ok(Skill {
        // No name has a comment in it, a description may well.
        name: field("name").map(|name| without_comment(&name).into()),
        description,
        is_for_user: field("disable-model-invocation").is_some_and(|value| {
            let value = without_comment(&value);
            ["true", "on", "yes"]
                .iter()
                .any(|yes| value.eq_ignore_ascii_case(yes))
        }),
    })
}

fn without_comment(value: &str) -> &str {
    value.split(" #").next().unwrap_or_default().trim()
}

/// A value on one line: a text, one in quotes, or a block with `>` or `|`.
fn value(parts: &[&str]) -> String {
    let (first, rest) = parts.split_first().unwrap_or((&"", &[]));
    let first = first.trim();
    let is_block = first.starts_with(['>', '|'])
        && first
            .chars()
            .skip(1)
            .all(|c| "+-".contains(c) || c.is_ascii_digit());
    let first = if is_block { "" } else { first };
    let words = std::iter::once(&first)
        .chain(rest)
        .flat_map(|line| line.split_whitespace());
    let text = words.collect::<Vec<_>>().join(" ");
    let inner = |quote: char| {
        let text = text.strip_prefix(quote)?;
        // After the last quote there can be a comment.
        let comments = text.match_indices(" #").map(|(at, _)| &text[..at]);
        std::iter::once(text)
            .chain(comments)
            .find_map(|text| text.trim_end().strip_suffix(quote))
    };
    let text = match (is_block, inner('"'), inner('\'')) {
        (false, Some(inner), _) => inner.replace("\\\"", "\""),
        (false, _, Some(inner)) => inner.replace("''", "'"),
        _ => text,
    };
    text.replace(char::is_control, " ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::harness::tools::tests::Project;
    use std::os::unix::fs::symlink;

    #[test]
    fn the_start_of_a_file() {
        for (text, name, description) in [
            (
                "name: a\ndescription: Do it: now # really",
                Some("a"),
                "Do it: now # really",
            ),
            (
                "description: \"say \\\"x\\\"\"\nname: 'it''s'",
                Some("it's"),
                "say \"x\"",
            ),
            (
                "description: >-\n  one\n  two\n\n  three\nname: b",
                Some("b"),
                "one two three",
            ),
            ("description: |\n  - x: y\n  z", None, "- x: y z"),
            (
                "description: one\n  two\nmetadata:\n  name: no\n  description: no",
                None,
                "one two",
            ),
            ("description: > 5 files", None, "> 5 files"),
            (
                "name: deploy # ours\ndescription: \"Ship #1 it\" # x",
                Some("deploy"),
                "Ship #1 it",
            ),
            ("description: 'a' # b # c", None, "a"),
            ("tools: [a,\n  b]\ndescription: d\nname:", None, "d"),
        ] {
            let skill = parse(&format!("---\n{text}\n---\nbody: x")).unwrap();
            assert_eq!(skill.name.as_deref(), name, "{text}");
            assert_eq!(skill.description, description, "{text}");
        }
        let windows = parse("\u{feff}---\r\ndescription: d\r\n---\r\n").unwrap();
        assert_eq!(windows.description, "d");
        for (value, expected) in [
            ("true", true),
            ("True # only me", true),
            ("on", true),
            ("false # true", false),
        ] {
            let text = format!("---\ndescription: d\ndisable-model-invocation: {value}\n---");
            assert_eq!(parse(&text).unwrap().is_for_user, expected, "{value}");
        }
        let long = format!("---\ndescription: {}\n---", "é".repeat(5000));
        assert_eq!(parse(&long).unwrap().description.len(), MAX_DESCRIPTION);
        for text in [
            "",
            "# a",
            "---\ndescription: d",
            "---\nname: a\n---",
            "---\n  x\n:\n---",
        ] {
            assert!(parse(text).is_err(), "{text}");
        }
    }

    /// What the user sees: each one with its place, and why the model does not have it.
    #[test]
    fn descriptions() {
        let p = Project::new();
        let (one, two) = (p.base.join("one"), p.base.join("two"));
        let put = |dir: &Path, name: &str, text: &str| {
            fs::create_dir_all(dir.join(name)).unwrap();
            fs::write(dir.join(name).join(FILE), text).unwrap();
        };
        let dirs = [one.clone(), two.clone()];
        assert_eq!(describe("Mine", &dirs, &|_| None, |_| true), "");
        put(&one, "a", "---\nname: ay\ndescription: A\n---");
        put(&one, "b", "---\ndescription: B\n---");
        let user = "---\ndescription: U\ndisable-model-invocation: true\n---";
        put(&one, "user", user);
        put(&two, "bad", "nothing");
        let long = "é".repeat(MAX_SHOWN + 1);
        put(&p.base, "real", &format!("---\ndescription: {long}\n---"));
        symlink(one.join("a"), two.join("again")).unwrap();
        symlink(p.base.join("real"), two.join("linked")).unwrap();
        let text = describe("Mine", &dirs, &|_| None, |line| {
            !line.starts_with("- b: B (")
        });
        let (base, cut) = (short(&p.base), "é".repeat(MAX_SHOWN));
        assert_eq!(
            text,
            format!(
                "Mine, in {base}/one:\n\n\
                 - **ay**: A\n  a/SKILL.md\n\
                 - **b**: B\n  b/SKILL.md; new or changed, the model knows it after /new\n\
                 - **user**: U\n  user/SKILL.md; not in the list of the model, /skill NAME uses it\n\
                 \nMine, in {base}/two:\n\n\
                 - **again**\n  again/SKILL.md; a link to {base}/one/a/SKILL.md; the same as \
                 {base}/one/a/SKILL.md\n\
                 - **bad**\n  bad/SKILL.md; not used: it does not start with ---\n\
                 - **linked**: {cut}…\n  linked/SKILL.md; a link to {base}/real/SKILL.md\n"
            )
        );
        // Those that are somewhere else can be read without a question, with their files.
        let places = real_places(&dirs);
        assert!(places.contains(&p.base.join("real")) && !places.contains(&two.join("bad")));

        for n in 0..30 {
            let text = format!("---\ndescription: {}\n---", "x".repeat(1000));
            put(&two, &format!("long{n}"), &text);
        }
        let text = describe("Mine", &dirs, &|_| None, |_| true);
        assert!(
            text.contains("not in the list of the model, there are too many. /skill NAME uses it")
        );
    }

    #[test]
    fn lists() {
        let p = Project::new();
        let (one, two) = (p.base.join("one"), p.base.join("two"));
        let put = |dir: &Path, name: &str, text: &str| {
            fs::create_dir_all(dir.join(name)).unwrap();
            fs::write(dir.join(name).join(FILE), text).unwrap();
        };
        let dirs = [one.clone(), two.clone(), p.base.join("none")];
        assert_eq!(list(&dirs, &|_| None), (String::new(), Vec::new()));
        put(&one, "b", "---\nname: bee\ndescription: B\n---\nBODY");
        put(&one, "a", "---\ndescription: A\n---");
        put(
            &one,
            "hidden",
            "---\ndescription: H\ndisable-model-invocation: true\n---",
        );
        put(&two, "bad", "nothing");
        fs::create_dir_all(two.join("empty")).unwrap();
        fs::create_dir_all(two.join("dir").join(FILE)).unwrap();
        fs::write(two.join("file"), "").unwrap();
        symlink(one.join("a"), two.join("again")).unwrap();
        let (text, warnings) = list(&dirs, &|_| None);
        let file = |name: &str| one.join(name).join(FILE).display().to_string();
        let expected = format!("- a: A ({})\n- bee: B ({})\n", file("a"), file("b"));
        assert!(
            text.ends_with(&format!("its directory.\n{expected}")),
            "{text}"
        );
        assert!(warnings.len() == 2 && warnings[0].contains("does not start with"));

        for n in 0..30 {
            let text = format!("---\ndescription: {}\n---", "x".repeat(1000));
            put(&two, &format!("long{n}"), &text);
        }
        let (text, warnings) = list(&dirs, &|_| None);
        assert!(text.len() < MAX_LIST + 500);
        assert!(warnings.last().unwrap().contains("too many skills"));
    }
}
