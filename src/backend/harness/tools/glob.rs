//! Patterns for the names of files. Our own, since the programs that search do not agree
//! about them.

/// The most ways that `{a,b}` can multiply to.
const MAX_WAYS: usize = 64;

/// The longest pattern in bytes.
const MAX_LENGTH: usize = 1000;

/// A pattern such as `*.rs`, `src/**/*.{c,h}` or `[a-z]?`.
pub struct Glob {
    /// One for each way through the braces, each with its parts between the slashes.
    ways: Vec<Vec<Part>>,
    /// Without a slash it is about the name in any directory.
    is_name: bool,
}

enum Part {
    /// `**`: any number of directories, also none.
    Any,
    Name(Vec<Mark>),
}

enum Mark {
    Star,
    One,
    Char(char),
    /// Whether these are the ones that do not fit, and ranges.
    Set(bool, Vec<(char, char)>),
}

impl Glob {
    pub fn new(text: &str) -> Result<Self, String> {
        let text = text.strip_prefix("./").unwrap_or(text);
        if text.trim().is_empty() {
            return Err("The pattern for names is empty.".into());
        }
        if text.starts_with('!') {
            // For rg it means all others. A letter would find nothing without a word about it.
            return Err("A pattern for names cannot leave out some with !.".into());
        }
        if text.len() > MAX_LENGTH {
            return Err(format!(
                "The pattern for names is longer than {MAX_LENGTH} bytes."
            ));
        }
        let mut ways = Vec::new();
        spread(text, &mut ways)?;
        let part = |part: &str| match part {
            "**" => Part::Any,
            _ => Part::Name(marks(part)),
        };
        Ok(Self {
            is_name: !text.contains('/'),
            ways: ways
                .iter()
                .map(|way| way.split('/').filter(|p| !p.is_empty()).map(part).collect())
                .collect(),
        })
    }

    /// Whether a path fits, relative to where the search starts.
    pub fn fits(&self, path: &str) -> bool {
        let path = match path.rsplit_once('/') {
            Some((_, name)) if self.is_name => name,
            _ => path,
        };
        let names: Vec<&str> = path.split('/').collect();
        self.ways.iter().any(|way| {
            fits(
                way,
                &names,
                |part| matches!(part, Part::Any),
                |part, name| match part {
                    Part::Any => true,
                    Part::Name(marks) => {
                        let chars: Vec<char> = name.chars().collect();
                        fits(marks, &chars, |mark| matches!(mark, Mark::Star), one)
                    }
                },
            )
        })
    }
}

fn one(mark: &Mark, c: &char) -> bool {
    match mark {
        Mark::Star | Mark::One => true,
        Mark::Char(other) => other == c,
        Mark::Set(is_not, ranges) => {
            ranges.iter().any(|(from, to)| (from..=to).contains(&c)) != *is_not
        }
    }
}

/// Whether a list fits a pattern in which some elements stand for any number of things. Only
/// the last one of those has to be tried again, so this takes no more than one length times
/// the other.
fn fits<P, T>(
    pattern: &[P],
    list: &[T],
    is_any: impl Fn(&P) -> bool,
    is_one: impl Fn(&P, &T) -> bool,
) -> bool {
    let (mut p, mut at) = (0, 0);
    let mut again: Option<(usize, usize)> = None;
    while let Some(item) = list.get(at) {
        match pattern.get(p) {
            Some(part) if is_any(part) => {
                again = Some((p + 1, at));
                p += 1;
            }
            Some(part) if is_one(part, item) => {
                p += 1;
                at += 1;
            }
            _ => {
                let Some((after, from)) = again else {
                    return false;
                };
                again = Some((after, from + 1));
                p = after;
                at = from + 1;
            }
        }
    }
    pattern.iter().skip(p).all(is_any)
}

/// Every way through the braces. One that is not closed is a normal character.
fn spread(text: &str, ways: &mut Vec<String>) -> Result<(), String> {
    let Some((start, middle, end)) = braces(text) else {
        if ways.len() == MAX_WAYS {
            return Err(format!("The braces give more than {MAX_WAYS} patterns."));
        }
        ways.push(text.into());
        return Ok(());
    };
    for choice in middle {
        spread(&format!("{start}{choice}{end}"), ways)?;
    }
    Ok(())
}

/// What is before the first braces, the choices in them, and what is after them.
fn braces(text: &str) -> Option<(&str, Vec<&str>, &str)> {
    let start = text.find('{')?;
    let (mut depth, mut from) = (0, start + 1);
    let mut choices = Vec::new();
    for (at, c) in text.char_indices().skip_while(|(at, _)| *at < start) {
        match c {
            '{' => depth += 1,
            ',' if depth == 1 => {
                choices.push(text.get(from..at)?);
                from = at + 1;
            }
            '}' => {
                depth -= 1;
                if depth == 0 {
                    choices.push(text.get(from..at)?);
                    return Some((text.get(..start)?, choices, text.get(at + 1..)?));
                }
            }
            _ => {}
        }
    }
    None
}

fn marks(text: &str) -> Vec<Mark> {
    let mut marks = Vec::new();
    let mut rest = text.chars();
    while let Some(c) = rest.next() {
        marks.push(match c {
            '*' => Mark::Star,
            '?' => Mark::One,
            '\\' => Mark::Char(rest.next().unwrap_or(c)),
            '[' => match set(rest.as_str()) {
                Some((set, after)) => {
                    rest = after.chars();
                    set
                }
                None => Mark::Char(c),
            },
            _ => Mark::Char(c),
        });
    }
    marks
}

/// What is in brackets, and the text after them. A `]` right at the start belongs to it.
fn set(text: &str) -> Option<(Mark, &str)> {
    let inner = text.strip_prefix(['!', '^']);
    let is_not = inner.is_some();
    let inner = inner.unwrap_or(text);
    let first = inner.chars().next()?.len_utf8();
    let end = first + inner.get(first..)?.find(']')?;
    let chars: Vec<char> = inner.get(..end)?.chars().collect();
    let mut ranges = Vec::new();
    let mut left = chars.as_slice();
    loop {
        left = match left {
            [from, '-', to, rest @ ..] => {
                ranges.push((*from, *to));
                rest
            }
            [one, rest @ ..] => {
                ranges.push((*one, *one));
                rest
            }
            [] => break,
        };
    }
    Some((Mark::Set(is_not, ranges), inner.get(end + 1..)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_paths() {
        for (glob, yes, no) in [
            (
                "*.rs",
                &["a.rs", "x/y/a.rs", ".rs"][..],
                &["a.rs.txt", "rs"][..],
            ),
            ("./a.txt", &["a.txt", "b/a.txt"], &["aa.txt"]),
            (
                "src/*.rs",
                &["src/a.rs"],
                &["src/x/a.rs", "a.rs", "x/src/a.rs"],
            ),
            ("/src/*.rs", &["src/a.rs"], &["x/src/a.rs"]),
            (
                "src/**/*.rs",
                &["src/a.rs", "src/x/y/a.rs"],
                &["a.rs", "src/a.c"],
            ),
            ("**/a/**", &["a/b", "x/a/b/c"], &["b/c"]),
            ("**/*.rs", &["a.rs", "x/a.rs"], &["a.c"]),
            ("*.{c,h}", &["a.c", "x/a.h"], &["a.{c,h}", "a.d"]),
            ("{a,b{1,2}}/*", &["a/x", "b1/x", "b2/x"], &["b/x"]),
            ("[a-c]?", &["ax", "cx"], &["dx", "a"]),
            ("[!a-c]", &["d", "é"], &["a"]),
            ("[]x]", &["]", "x"], &["["]),
            ("a[", &["a["], &["a"]),
            ("a{b", &["a{b"], &["ab"]),
            (r"\*", &["*"], &["a"]),
            ("a*b*c", &["abc", "a-b-b-c"], &["ab", "acb"]),
            ("*é?", &["éé!"], &["é"]),
        ] {
            let made = Glob::new(glob).unwrap();
            yes.iter().for_each(|p| assert!(made.fits(p), "{glob} {p}"));
            no.iter().for_each(|p| assert!(!made.fits(p), "{glob} {p}"));
        }
        assert!(Glob::new("  ").is_err());
        assert!(Glob::new("!*.txt").is_err());
        assert!(Glob::new(&"{a,b}".repeat(7)).is_err());
        assert!(Glob::new(&"{a}".repeat(100_000)).is_err());
    }

    /// The model writes the pattern: a bad one must not keep us busy.
    #[test]
    fn a_pattern_that_is_hard() {
        let start = std::time::Instant::now();
        let glob = Glob::new(&format!("{}b", "**/*a*a*a*a/".repeat(20))).unwrap();
        assert!(!glob.fits(&"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/".repeat(80)));
        assert!(start.elapsed().as_secs() < 2);
    }
}
