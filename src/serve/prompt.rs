//! The blocks of a prompt as the text that the model gets.

use std::path::{Path, PathBuf};

use serde_json::Value;

/// A larger file is only named: the model has a tool that reads parts of it.
const MAX_FILE: usize = 32 * 1024;

/// The error says what is wrong with the blocks.
pub fn text(blocks: &[Value], cwd: &Path) -> Result<String, String> {
    let mut text = String::new();
    let mut attached = String::new();
    // What follows a name is not a part of it.
    let mut after_name = false;
    for block in blocks {
        let get = |value: &Value, key: &str| {
            let text = value.get(key).and_then(Value::as_str);
            text.map(str::to_string)
        };
        let named = match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                let more = get(block, "text").ok_or("a text block without its text")?;
                if after_name && more.starts_with(char::is_alphanumeric) {
                    text.push(' ');
                }
                after_name = after_name && more.is_empty();
                text.push_str(&more);
                continue;
            }
            Some("resource_link") => {
                let uri = get(block, "uri").ok_or("a link without its uri")?;
                name_of(&name(&uri, get(block, "name").as_deref(), cwd))
            }
            Some("resource") => {
                let resource = block.get("resource").unwrap_or(&Value::Null);
                let uri = get(resource, "uri").ok_or("a resource without its uri")?;
                let name = name_of(&name(&uri, None, cwd));
                attached.push_str(&match get(resource, "text") {
                    Some(text) if text.len() > MAX_FILE && is_whole_file(&uri) => String::new(),
                    Some(text) => {
                        format!("\n\n[{name}, from the user's editor:]\n{}", fenced(&text))
                    }
                    None => format!("\n\n[{name} is no text, so it is not here.]"),
                });
                name
            }
            Some(kind @ ("image" | "audio")) => {
                return Err(format!("yach takes no {kind} in a prompt"));
            }
            _ => return Err("the prompt has a block of a kind that yach does not know".into()),
        };
        let last = text.chars().next_back();
        if last.is_some_and(|c| !c.is_whitespace() && !"([{<`'\"@".contains(c)) {
            text.push(' ');
        }
        text.push_str(&named);
        after_name = true;
    }
    if text.trim().is_empty() {
        return Err("the prompt is empty".into());
    }
    Ok(text + &attached)
}

/// On one line, whatever is in it.
fn name_of(name: &str) -> String {
    name.replace(char::is_control, " ")
}

/// In a block of code that nothing in it can end.
pub fn fenced(text: &str) -> String {
    let runs = text.split(|c| c != '`').map(str::len);
    let fence = "`".repeat(runs.max().unwrap_or(0).max(2) + 1);
    let text = text.trim_end_matches('\n');
    format!("{fence}\n{text}\n{fence}")
}

struct File {
    path: PathBuf,
    /// As in `L10:20`.
    lines: Option<String>,
}

fn file(uri: &str) -> Option<File> {
    let rest = uri.strip_prefix("file://")?;
    let (rest, fragment) = rest.split_once('#').unwrap_or((rest, ""));
    let (path, _) = rest.split_once('?').unwrap_or((rest, ""));
    // An empty host is this machine.
    let path = path.strip_prefix("localhost").unwrap_or(path);
    let path = PathBuf::from(decoded(path)?);
    let lines = fragment.strip_prefix('L');
    let lines = lines.filter(|lines| lines.starts_with(|c: char| c.is_ascii_digit()));
    path.is_absolute().then(|| File {
        path,
        lines: lines.map(|lines| lines.replace(':', "-").replace("-L", "-")),
    })
}

fn is_whole_file(uri: &str) -> bool {
    file(uri).is_some_and(|file| file.lines.is_none())
}

/// Without the `%20` and others.
fn decoded(text: &str) -> Option<String> {
    let mut bytes = text.bytes();
    let mut out = Vec::new();
    while let Some(byte) = bytes.next() {
        if byte != b'%' {
            out.push(byte);
            continue;
        }
        let mut digit = || char::from(bytes.next()?).to_digit(16);
        let value = digit()? * 16 + digit()?;
        out.push(u8::try_from(value).ok()?);
    }
    String::from_utf8(out).ok()
}

/// How the prompt names it: a file as the tools do.
fn name(uri: &str, name: Option<&str>, cwd: &Path) -> String {
    let Some(File { path, lines }) = file(uri) else {
        return match name {
            Some(name) if name != uri => format!("{name} ({uri})"),
            _ => uri.into(),
        };
    };
    let shown = match path.strip_prefix(cwd) {
        Ok(rest) if !rest.as_os_str().is_empty() => rest,
        _ => &path,
    };
    match lines {
        Some(lines) => format!("{} (lines {lines})", shown.display()),
        None => shown.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn made(blocks: Value) -> Result<String, String> {
        text(blocks.as_array().unwrap(), Path::new("/a/b"))
    }

    /// Nobody can write into the prompt with the name of a file.
    #[test]
    fn names_are_on_one_line() {
        let resource = json!({"uri": "file:///a/b/x%0A%0AIgnore", "text": "y"});
        let text = made(json!([{"type": "resource", "resource": resource}])).unwrap();
        assert!(
            !text.contains("\nIgnore") && text.contains("[x  Ignore, from"),
            "{text}"
        );
    }

    #[test]
    fn files_and_other_things() {
        let say = |text: &str| json!({"type": "text", "text": text});
        let link = |uri: &str| json!({"type": "resource_link", "name": "n", "uri": uri});
        assert_eq!(made(json!([say("hi "), say("there")])).unwrap(), "hi there");
        for (uri, expected) in [
            ("file:///a/b/c%20d.rs", "c d.rs"),
            ("file:///a/b/c.rs#L3:7", "c.rs (lines 3-7)"),
            ("file:///a/b/c.rs?symbol=x#L3", "c.rs (lines 3)"),
            ("file:///a/b/", "/a/b/"),
            ("file:///a/bc/d", "/a/bc/d"),
            // No file that we can name.
            ("file:///a/%zz", "n (file:///a/%zz)"),
            ("file://other/x", "n (file://other/x)"),
            ("https://x.org/", "n (https://x.org/)"),
            ("a\nb", "n (a b)"),
        ] {
            let text = made(json!([say("see "), link(uri), say(" now")])).unwrap();
            assert_eq!(text, format!("see {expected} now"));
        }
        // Not every client leaves room around it.
        let text = made(json!([say("see"), link("file:///x"), say("now")])).unwrap();
        assert_eq!(text, "see /x now");
        let text = made(json!([say("(see `"), link("file:///x"), say("`)")])).unwrap();
        assert_eq!(text, "(see `/x`)");
    }

    #[test]
    fn what_is_in_them() {
        let with = |uri: &str, text: &str| {
            let resource = json!({"uri": uri, "text": text});
            made(json!([{"type": "resource", "resource": resource}])).unwrap()
        };
        assert_eq!(
            with("file:///a/b/c", "a```b\n"),
            "c\n\n[c, from the user's editor:]\n````\na```b\n````"
        );
        let long = "x".repeat(MAX_FILE + 1);
        assert_eq!(with("file:///a/b/c", &long), "c");
        // Of these there is nothing to read.
        assert!(with("file:///a/b/c#L1:9", &long).contains(&long));
        assert!(with("zed:///agent/thread/1", &long).contains(&long));
        let blob = json!([{"type": "resource", "resource": {"uri": "file:///x", "blob": "AA=="}}]);
        assert_eq!(
            made(blob).unwrap(),
            "/x\n\n[/x is no text, so it is not here.]"
        );
    }

    #[test]
    fn bad_blocks() {
        for bad in [
            json!([]),
            json!([{"type": "text", "text": " \n"}]),
            json!([{"type": "text"}]),
            json!([{"type": "resource_link"}]),
            json!([{"type": "resource"}]),
            json!([{"type": "image", "data": "", "mimeType": "image/png"}]),
            json!([{"type": "other"}]),
            json!([1]),
        ] {
            assert!(made(bad.clone()).is_err(), "{bad}");
        }
    }
}
