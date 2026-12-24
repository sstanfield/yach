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

/// The longest description, as the specification has it.
const MAX_DESCRIPTION: usize = 1024;

/// The most of a list. All of it is in every request.
const MAX_LIST: usize = 16 * 1024;

/// The list of the skills in these directories, nothing if there are none, and what the user
/// should know about it.
pub fn list(dirs: &[PathBuf]) -> (String, Vec<String>) {
    let mut out = String::new();
    let mut warnings = Vec::new();
    let mut left_out = 0;
    let mut seen = Vec::new();
    for path in dirs.iter().flat_map(|dir| files(dir)) {
        // The same one by a link, as many have it for more than one agent.
        let real = path.canonicalize().unwrap_or_else(|_| path.clone());
        if seen.contains(&real) {
            continue;
        }
        seen.push(real);
        let skill = start(&path)
            .map_err(|err| err.to_string())
            .and_then(|text| parse(&text));
        match skill {
            Ok(skill) if skill.is_for_user => {}
            Ok(skill) => {
                let dir = path.parent().and_then(Path::file_name);
                let dir = dir.unwrap_or_default().to_string_lossy();
                let name = skill.name.unwrap_or_else(|| dir.into());
                let line = format!("- {name}: {} ({})\n", skill.description, path.display());
                if out.len() + line.len() > MAX_LIST {
                    left_out += 1;
                } else {
                    out.push_str(&line);
                }
            }
            Err(why) => warnings.push(format!("the skill {} is not used: {why}", path.display())),
        }
    }
    if left_out > 0 {
        warnings.push(format!(
            "there are too many skills, the model does not know about {left_out} of them"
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
        name: field("name"),
        description,
        is_for_user: field("disable-model-invocation").as_deref() == Some("true"),
    })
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
    let inner = |quote: char| text.strip_prefix(quote)?.strip_suffix(quote);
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
            ("tools: [a,\n  b]\ndescription: d\nname:", None, "d"),
        ] {
            let skill = parse(&format!("---\n{text}\n---\nbody: x")).unwrap();
            assert_eq!(skill.name.as_deref(), name, "{text}");
            assert_eq!(skill.description, description, "{text}");
        }
        let windows = parse("\u{feff}---\r\ndescription: d\r\n---\r\n").unwrap();
        assert_eq!(windows.description, "d");
        assert!(
            parse("---\ndescription: d\ndisable-model-invocation: true\n---")
                .unwrap()
                .is_for_user
        );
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

    #[test]
    fn lists() {
        let p = Project::new();
        let (one, two) = (p.base.join("one"), p.base.join("two"));
        let put = |dir: &Path, name: &str, text: &str| {
            fs::create_dir_all(dir.join(name)).unwrap();
            fs::write(dir.join(name).join(FILE), text).unwrap();
        };
        let dirs = [one.clone(), two.clone(), p.base.join("none")];
        assert_eq!(list(&dirs), (String::new(), Vec::new()));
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
        let (text, warnings) = list(&dirs);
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
        let (text, warnings) = list(&dirs);
        assert!(text.len() < MAX_LIST + 500);
        assert!(warnings.last().unwrap().contains("too many skills"));
    }
}
