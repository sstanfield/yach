//! The part of YAML that configuration files use. JSON is a part of YAML, so this reads
//! both, and it knows the line of everything.
//!
//! What is left out is an error, never read as something else: anchors, tags, texts over
//! several lines, and more than one document.

use serde_json::{Map, Number, Value};

use super::ConfigError;

/// Nobody nests a configuration so deep, and the stack has an end.
const MAX_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    Null,
    Bool(bool),
    /// And how it is written: it can be meant as a text.
    Number(Number, String),
    Text(String),
    List(Vec<Node>),
    /// In the order of the file. No key is there twice.
    Map(Vec<(Key, Node)>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    pub name: String,
    pub line: usize,
}

/// A value and the line where it starts.
#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    pub kind: Kind,
    pub line: usize,
}

impl Node {
    /// A text. A number counts too, but nothing that is empty.
    pub fn text(&self) -> Option<&str> {
        match &self.kind {
            Kind::Text(text) | Kind::Number(_, text) if !text.is_empty() => Some(text),
            _ => None,
        }
    }

    /// `on` and `off` too, which YAML once had.
    pub fn bool(&self) -> Option<bool> {
        match &self.kind {
            Kind::Bool(is) => Some(*is),
            Kind::Text(text) if text == "on" => Some(true),
            Kind::Text(text) if text == "off" => Some(false),
            _ => None,
        }
    }

    /// A whole number above 0.
    pub fn count(&self) -> Option<u64> {
        match &self.kind {
            Kind::Number(number, _) => number.as_u64().filter(|n| *n > 0),
            _ => None,
        }
    }

    pub fn list(&self) -> Option<&[Node]> {
        match &self.kind {
            Kind::List(list) => Some(list),
            _ => None,
        }
    }

    pub fn map(&self) -> Option<&[(Key, Node)]> {
        match &self.kind {
            Kind::Map(map) => Some(map),
            _ => None,
        }
    }

    pub fn json(&self) -> Value {
        match &self.kind {
            Kind::Null => Value::Null,
            Kind::Bool(is) => Value::Bool(*is),
            Kind::Number(number, _) => Value::Number(number.clone()),
            Kind::Text(text) => Value::String(text.clone()),
            Kind::List(list) => Value::Array(list.iter().map(Node::json).collect()),
            Kind::Map(map) => Value::Object(object(map)),
        }
    }
}

pub fn object(map: &[(Key, Node)]) -> Map<String, Value> {
    map.iter()
        .map(|(key, node)| (key.name.clone(), node.json()))
        .collect()
}

/// YAML has more forms than JSON: `.95`, `1.`, `+1`, `0x1f` and `0o17`. Not `007`, which was
/// something else in older versions.
fn number(text: &str) -> Option<Number> {
    if let Ok(number) = serde_json::from_str(text) {
        return Some(number);
    }
    for (start, radix) in [("0x", 16), ("0o", 8)] {
        let digits = text.strip_prefix(start);
        let digits = digits.filter(|digits| !digits.starts_with('+'));
        if let Some(digits) = digits {
            return u64::from_str_radix(digits, radix).ok().map(Number::from);
        }
    }
    let plain = text.strip_prefix('+').unwrap_or(text);
    if plain != text && !plain.starts_with(['+', '-']) {
        return number(plain);
    }
    let digits = plain.strip_prefix('-').unwrap_or(plain);
    let whole = digits.split('.').next().unwrap_or_default();
    let is_one = digits.contains('.') && digits.contains(|c: char| c.is_ascii_digit());
    let is_old = whole.len() > 1 && whole.starts_with('0');
    let is_plain = digits
        .bytes()
        .all(|b| b.is_ascii_digit() || b".eE+-".contains(&b));
    let value = plain
        .parse()
        .ok()
        .filter(|_| is_one && is_plain && !is_old)?;
    Number::from_f64(value)
}

type Result<T> = std::result::Result<T, ConfigError>;

/// Read a file. An empty one is `Null`.
pub fn parse(text: &str) -> Result<Node> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut parser = Parser {
        text,
        at: 0,
        line: 1,
        start: 0,
        depth: 0,
    };
    parser.skip()?;
    if parser.is_mark("---") {
        parser.at += 3;
        parser.skip()?;
    }
    let node = parser.block(0)?;
    parser.skip()?;
    if parser.is_mark("---") || parser.is_mark("...") {
        return Err(parser.error("only one document can be in a file"));
    }
    match parser.peek() {
        None => Ok(node),
        Some(_) => Err(parser.error("this does not belong to anything before it")),
    }
}

struct Parser<'a> {
    text: &'a str,
    /// The next byte, and its line.
    at: usize,
    line: usize,
    /// Where that line starts.
    start: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn error(&self, message: impl Into<String>) -> ConfigError {
        ConfigError {
            line: self.line,
            message: message.into(),
        }
    }

    fn rest(&self) -> &'a str {
        self.text.get(self.at..).unwrap_or_default()
    }

    /// What is left of the line.
    fn rest_of_line(&self) -> &'a str {
        self.rest().lines().next().unwrap_or_default()
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn column(&self) -> usize {
        self.at - self.start
    }

    fn is_at_start(&self) -> bool {
        let before = self.text.get(self.start..self.at).unwrap_or_default();
        before.trim_start_matches(' ').is_empty()
    }

    /// `---` or `...`, between documents.
    fn is_mark(&self, mark: &str) -> bool {
        self.at == self.start && self.starts_item(mark)
    }

    /// `-` or a mark, with nothing behind it that belongs to it.
    fn starts_item(&self, mark: &str) -> bool {
        self.rest()
            .strip_prefix(mark)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t', '\r', '\n']))
    }

    /// Skip space and a comment in this line. True at its end.
    fn skip_in_line(&mut self) -> bool {
        let line = self.rest_of_line();
        let text = line.trim_start_matches([' ', '\t']);
        let spaces = line.len() - text.len();
        let is_new = self.at == self.start || spaces > 0;
        if text.is_empty() || (text.starts_with('#') && is_new) {
            self.at += line.len();
            return true;
        }
        self.at += spaces;
        false
    }

    /// Skip space, comments and ends of lines, up to the next thing.
    fn skip(&mut self) -> Result<()> {
        while self.skip_in_line() {
            match self.rest().find('\n') {
                Some(end) => {
                    self.at += end + 1;
                    self.start = self.at;
                    self.line += 1;
                }
                None => {
                    self.at = self.text.len();
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// As `skip`, where the indentation counts.
    fn skip_to_block(&mut self) -> Result<()> {
        self.skip()?;
        let before = self.text.get(self.start..self.at).unwrap_or_default();
        if self.peek().is_some() && before.trim_start_matches(' ').starts_with('\t') {
            return Err(self.error("this line starts with a tab, YAML takes only spaces there"));
        }
        Ok(())
    }

    /// The value that starts at the next thing, `Null` if that is left of the column.
    fn block(&mut self, least: usize) -> Result<Node> {
        self.skip_to_block()?;
        let line = self.line;
        let column = self.column();
        let is_over = self.peek().is_none() || self.is_mark("---") || self.is_mark("...");
        if is_over || (column < least && self.is_at_start()) {
            let kind = Kind::Null;
            return Ok(Node { kind, line });
        }
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(self.error("this is nested too deep"));
        }
        let kind = if self.starts_item("-") {
            self.block_list(column)?
        } else if self.key()?.is_some() {
            self.block_map(column)?
        } else {
            self.value()?
        };
        self.depth -= 1;
        Ok(Node { kind, line })
    }

    fn block_list(&mut self, column: usize) -> Result<Kind> {
        let mut list = Vec::new();
        loop {
            self.at += 1;
            list.push(self.block(column + 1)?);
            self.skip_to_block()?;
            if self.peek().is_none() || self.column() < column {
                return Ok(Kind::List(list));
            }
            if self.column() > column {
                return Err(self.error("this is further right than the lines it belongs to"));
            }
            if !self.starts_item("-") {
                // The next key after a list that is not further right than its key.
                return Ok(Kind::List(list));
            }
        }
    }

    fn block_map(&mut self, column: usize) -> Result<Kind> {
        let mut map: Vec<(Key, Node)> = Vec::new();
        loop {
            let line = self.line;
            let Some((name, len)) = self.key()? else {
                return Err(self.error("here must be a key, a colon and a space: \"key: value\""));
            };
            self.at += len;
            self.add_key(&map, &name)?;
            let is_empty = self.skip_in_line();
            let value = if is_empty {
                self.skip_to_block()?;
                // A list may start below its key and not further right.
                let is_list = self.column() == column && self.starts_item("-");
                self.block(if is_list { column } else { column + 1 })?
            } else {
                if self.starts_item("-") {
                    return Err(self.error("a list with - starts in the next line"));
                }
                if !self.starts_flow() && self.key()?.is_some() {
                    let why = "there are two keys in this line. A text with \": \" needs quotes";
                    return Err(self.error(why));
                }
                let kind = self.value()?;
                Node { kind, line }
            };
            map.push((Key { name, line }, value));
            self.skip_to_block()?;
            if self.peek().is_none() || self.column() < column {
                return Ok(Kind::Map(map));
            }
            if self.column() > column {
                let why = "this is further right than the key it belongs to. A text has to be in \
                           one line";
                return Err(self.error(why));
            }
            if self.is_mark("---") || self.is_mark("...") {
                return Ok(Kind::Map(map));
            }
        }
    }

    fn add_key(&self, map: &[(Key, Node)], name: &str) -> Result<()> {
        // YAML forbids it, and JSON lets the last one win without a word.
        match map.iter().any(|(key, _)| key.name == name) {
            true => Err(self.error(format!("{name:?} is there twice"))),
            false => Ok(()),
        }
    }

    fn starts_flow(&self) -> bool {
        self.rest().starts_with(['{', '['])
    }

    /// The key of a block that starts here, and the bytes with its colon. `None` if this
    /// is something else.
    fn key(&self) -> Result<Option<(String, usize)>> {
        let line = self.rest_of_line();
        let is_colon = |rest: &str| {
            let rest = rest.strip_prefix(':');
            rest.is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t']))
        };
        if line.starts_with(['"', '\'']) {
            let (name, len) = self.quoted()?;
            let after = line.get(len..).unwrap_or_default();
            let spaces = after.len() - after.trim_start().len();
            let is_key = is_colon(after.trim_start());
            return Ok(is_key.then_some((name, len + spaces + 1)));
        }
        if self.starts_flow() {
            return Ok(None);
        }
        // A comment ends the text, and what comes after it is no key.
        let mut marks = line.match_indices('#').map(|(at, _)| at);
        let end = marks.find(|at| line.get(..*at).is_some_and(|b| b.ends_with([' ', '\t'])));
        let end = end.unwrap_or(line.len());
        let line = line.get(..end).unwrap_or_default();
        let colon = line.match_indices(':').map(|(at, _)| at);
        let mut colon = colon.filter(|at| is_colon(line.get(*at..).unwrap_or_default()));
        let Some(at) = colon.next() else {
            return Ok(None);
        };
        let name = line.get(..at).unwrap_or_default().trim_end();
        self.check_plain(name)?;
        Ok(Some((name.into(), at + 1)))
    }

    /// A value that starts here and is alone in its line, or its last line.
    fn value(&mut self) -> Result<Kind> {
        let kind = if self.starts_flow() {
            self.flow()?.kind
        } else {
            self.scalar(false)?
        };
        if !self.skip_in_line() {
            let left = self.rest_of_line().trim_end();
            return Err(self.error(format!("{left:?} is behind the end of the value")));
        }
        Ok(kind)
    }

    /// A value in brackets, or one in them. Lines and indentation do not count.
    fn flow(&mut self) -> Result<Node> {
        let line = self.line;
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(self.error("this is nested too deep"));
        }
        let kind = match self.peek() {
            Some('[') => self.flow_list()?,
            Some('{') => self.flow_map()?,
            _ => self.scalar(true)?,
        };
        self.depth -= 1;
        Ok(Node { kind, line })
    }

    /// After a part of what is in brackets: true if that was the last one.
    fn flow_end(&mut self, close: char, opened: usize) -> Result<bool> {
        self.skip()?;
        match self.peek() {
            Some(',') => {
                self.at += 1;
                self.skip()?;
                Ok(false)
            }
            Some(c) if c == close => Ok(true),
            Some(c) => Err(self.error(format!("here must be a comma or {close}, not {c:?}"))),
            None => Err(self.not_closed(close, opened)),
        }
    }

    fn not_closed(&self, close: char, opened: usize) -> ConfigError {
        ConfigError {
            line: opened,
            message: format!("there is no {close} for what is opened here"),
        }
    }

    fn flow_list(&mut self) -> Result<Kind> {
        let opened = self.line;
        self.at += 1;
        self.skip()?;
        let mut list = Vec::new();
        while self.peek() != Some(']') {
            if self.peek().is_none() {
                return Err(self.not_closed(']', opened));
            }
            list.push(self.flow()?);
            if self.flow_end(']', opened)? {
                break;
            }
        }
        self.at += 1;
        Ok(Kind::List(list))
    }

    fn flow_map(&mut self) -> Result<Kind> {
        let opened = self.line;
        self.at += 1;
        self.skip()?;
        let mut map: Vec<(Key, Node)> = Vec::new();
        while self.peek() != Some('}') {
            let line = self.line;
            let name = match self.peek() {
                None => return Err(self.not_closed('}', opened)),
                Some('"' | '\'') => {
                    let (name, len) = self.quoted()?;
                    self.at += len;
                    name
                }
                Some(_) => self.plain(true)?.into(),
            };
            self.add_key(&map, &name)?;
            self.skip()?;
            if self.peek() != Some(':') {
                let why = format!("{name:?} has no value. A text with {{ needs quotes");
                return Err(self.error(why));
            }
            self.at += 1;
            self.skip()?;
            let value = match self.peek() {
                Some(',' | '}') => Node {
                    kind: Kind::Null,
                    line,
                },
                None => return Err(self.not_closed('}', opened)),
                Some(_) => self.flow()?,
            };
            map.push((Key { name, line }, value));
            if self.flow_end('}', opened)? {
                break;
            }
        }
        self.at += 1;
        Ok(Kind::Map(map))
    }

    fn scalar(&mut self, in_flow: bool) -> Result<Kind> {
        if self.rest().starts_with(['"', '\'']) {
            let (text, len) = self.quoted()?;
            self.at += len;
            return Ok(Kind::Text(text));
        }
        let text = self.plain(in_flow)?;
        Ok(match text {
            "null" | "Null" | "NULL" | "~" => Kind::Null,
            "true" | "True" | "TRUE" => Kind::Bool(true),
            "false" | "False" | "FALSE" => Kind::Bool(false),
            text => match number(text) {
                Some(number) => Kind::Number(number, text.into()),
                None => Kind::Text(text.into()),
            },
        })
    }

    /// A text without quotes.
    fn plain(&mut self, in_flow: bool) -> Result<&'a str> {
        let line = self.rest_of_line();
        let mut end = line.len();
        let mut before = ' ';
        for (at, c) in line.char_indices() {
            let next = line.get(at + 1..).and_then(|rest| rest.chars().next());
            let is_end = match c {
                '#' => before == ' ' || before == '\t',
                ',' | '[' | ']' | '{' | '}' => in_flow,
                ':' => {
                    let ends = [' ', '\t', ',', '[', ']', '{', '}'];
                    in_flow && next.is_none_or(|next| ends.contains(&next))
                }
                _ => false,
            };
            if is_end {
                end = at;
                break;
            }
            before = c;
        }
        let text = line.get(..end).unwrap_or_default().trim_end();
        self.check_plain(text)?;
        if in_flow && text.starts_with('?') {
            return Err(self.error("a text that starts with ? needs quotes here"));
        }
        self.at += text.len();
        Ok(text)
    }

    /// What starts like this means something else in YAML, or nothing yet.
    fn check_plain(&self, text: &str) -> Result<()> {
        let why = match text.chars().next() {
            None => "there is a value missing".to_string(),
            Some('|' | '>') => "a text over several lines is not supported here".into(),
            Some(c) if "&*!%@`".contains(c) => {
                format!("a text that starts with {c} needs quotes")
            }
            Some(c) if ",[]{}".contains(c) => format!("{c} is at a wrong place"),
            Some('?' | '-') if text.chars().nth(1).is_none_or(|c| c == ' ') => {
                "a text that starts like this needs quotes".into()
            }
            Some(_) => return Ok(()),
        };
        Err(self.error(why))
    }

    /// A text in quotes that starts here, and its bytes with them.
    fn quoted(&self) -> Result<(String, usize)> {
        let line = self.rest_of_line();
        let open = || self.error("the end of the quotes is not in this line");
        if line.starts_with('\'') {
            // Two of them are one in the text.
            let mut text = String::new();
            let mut chars = line.char_indices().skip(1).peekable();
            while let Some((at, c)) = chars.next() {
                if c == '\'' && chars.next_if(|(_, c)| *c == '\'').is_none() {
                    return Ok((text, at + 1));
                }
                text.push(c);
            }
            return Err(open());
        }
        let mut escaped = false;
        let end = line.char_indices().skip(1).find(|(_, c)| {
            let is_end = *c == '"' && !escaped;
            escaped = *c == '\\' && !escaped;
            is_end
        });
        let len = end.ok_or_else(open)?.0 + 1;
        // The escapes of JSON. YAML has some more that nobody uses.
        let text = line.get(..len).unwrap_or_default().replace('\t', "\\t");
        let text = serde_json::from_str(&text);
        let text = text.map_err(|_| {
            self.error("there is a wrong \\ in this text. In '…' it is a usual character")
        })?;
        Ok((text, len))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn json(text: &str) -> Value {
        parse(text).unwrap_or_else(|e| panic!("{text}: {e}")).json()
    }

    #[test]
    fn what_yaml_means() {
        for (text, value) in [
            ("", json!(null)),
            ("# only this\n\n  # and that", json!(null)),
            ("---\na: 1", json!({"a": 1})),
            ("a: b c # d\r\ne: f#g\r\n", json!({"a": "b c", "e": "f#g"})),
            (
                "a: b\t# c: d\ne:\n- f\t# g: h\n",
                json!({"a": "b", "e": ["f"]}),
            ),
            (
                "\u{feff}a: ~\nb:\nc: null",
                json!({"a": null, "b": null, "c": null}),
            ),
            (
                "a: true\nb: False\nc: on",
                json!({"a": true, "b": false, "c": "on"}),
            ),
            (
                "a: -1\nb: 1.5e3\nc: 007\nd: 1.2.3\ne: 0x1",
                json!({"a": -1, "b": 1.5e3, "c": "007", "d": "1.2.3", "e": 1}),
            ),
            (
                "a: .95\nb: +1\nc: 1.\nd: 0o17\ne: -.5\nf: .\ng: +-1\nh: 0xg\ni: .inf",
                json!({"a": 0.95, "b": 1, "c": 1.0, "d": 15, "e": -0.5,
                    "f": ".", "g": "+-1", "h": "0xg", "i": ".inf"}),
            ),
            (
                "u: http://h:1/v1\nm: q:low\nt: ~/x",
                json!({"u": "http://h:1/v1", "m": "q:low", "t": "~/x"}),
            ),
            (
                r#"a: "x\n\u00e4 # \"" # c
b: 'it''s \n'
"c d": ''"#,
                json!({"a": "x\nä # \"", "b": "it's \\n", "c d": ""}),
            ),
            (
                "a:\n  b:\n    c: 1\n  d: 2\ne: 3",
                json!({"a": {"b": {"c": 1}, "d": 2}, "e": 3}),
            ),
            (
                "a:\n  - x\n  - y: 1\n    z: 2\n  -\n    w: 3\n  - - 4\n    - 5\n  -\nb: 1",
                json!({"a": ["x", {"y": 1, "z": 2}, {"w": 3}, [4, 5], null], "b": 1}),
            ),
            // Not further right than the key.
            ("a:\n- x\n- y\nb: 1", json!({"a": ["x", "y"], "b": 1})),
            ("- a\n- b", json!(["a", "b"])),
            (
                "a: [x, 'y, z', -w, [1, 2,],\n # c\n\t3]\nb: {c: d, \"e\":[], f: , g: {}}",
                json!({"a": ["x", "y, z", "-w", [1, 2], 3],
                       "b": {"c": "d", "e": [], "f": null, "g": {}}}),
            ),
            (
                "a: {u: http://x/y, m: q:low}",
                json!({"a": {"u": "http://x/y", "m": "q:low"}}),
            ),
            ("a: \"b\tc\"", json!({"a": "b\tc"})),
            ("x", json!("x")),
        ] {
            assert_eq!(json(text), value, "{text}");
        }
    }

    #[test]
    fn json_is_yaml() {
        let value = json!({"a": [1, -2.5, 1e30, true, null, "x: y # z, [", ""],
                           "b\"\\ \u{1}\u{1f600}": {"c": {}, "d": [[], [{}]]}, "": "~"});
        assert_eq!(json(&value.to_string()), value);
        let pretty = serde_json::to_string_pretty(&value).unwrap();
        assert_eq!(json(&pretty), value);
        assert_eq!(json(&pretty.replace("  ", "\t")), value);
        assert_eq!(json(r#"{"a":"\ud83d\ude00"}"#), json!({"a": "\u{1f600}"}));
    }

    /// Never something else than YAML would say.
    #[test]
    fn what_is_left_out_is_an_error() {
        for (text, line, part) in [
            ("a: &x 1", 1, "needs quotes"),
            ("a: *x", 1, "needs quotes"),
            ("a: !!str 1", 1, "needs quotes"),
            ("a: 1\nb: |\n  x", 2, "several lines"),
            ("a: >-\n  x", 1, "several lines"),
            ("a: x\n  y", 2, "one line"),
            ("a: \"x\n  y\"", 1, "quotes"),
            ("a: 'x", 1, "quotes"),
            ("a: \"\\q\"", 1, "wrong \\"),
            ("a: 1\n---\nb: 2", 2, "one document"),
            ("---\n---\nb: 2", 2, "one document"),
            (" ---\nb: 2", 2, "belong to anything"),
            ("a: 1\nb: 2\na: 3", 3, "\"a\" is there twice"),
            ("{\"a\": 1,\n\"a\": 2}", 2, "\"a\" is there twice"),
            ("a: b: c", 1, "two keys"),
            ("a: - b", 1, "next line"),
            ("a: 1\n b: 2", 2, "further right"),
            ("a:\n    b: 1\n  c: 2", 3, "further right"),
            ("a:\n  - b\n    - c", 3, "further right"),
            ("a: 1\nb", 2, "must be a key"),
            ("a:1\nb: 2", 2, "belong to anything"),
            ("a:\n\tb: 1", 2, "tab"),
            ("- a\nb: 1", 2, "belong to anything"),
            ("a: [1, 2", 1, "no ]"),
            ("a: {b: 1\nc: 2}", 2, "comma"),
            ("\n{\"a\": 1", 2, "no }"),
            ("a: [1] 2", 1, "behind the end"),
            ("a: \"b\" c", 1, "behind the end"),
            ("a: [-w, {project}]", 1, "needs quotes"),
            ("a: ]", 1, "wrong place"),
            ("? a", 1, "needs quotes"),
            ("[?a]", 1, "needs quotes"),
            (": a", 1, "missing"),
            ("[1, , 2]", 1, "missing"),
        ] {
            let error = parse(text).expect_err(text);
            assert_eq!(error.line, line, "{text}: {error}");
            assert!(error.message.contains(part), "{text}: {error}");
        }
        let deep = "[".repeat(100_000);
        assert!(parse(&deep).unwrap_err().message.contains("deep"));
        assert!(
            parse(&"- ".repeat(100_000))
                .unwrap_err()
                .message
                .contains("deep")
        );
    }

    /// Anything can be in a file while it is written. No panic, and always an end.
    #[test]
    fn half_a_file() {
        let text = "---\na: [x, {b: 'c', \"d\\\\\": ä}]\ne:\n  - f: ~ # g\n    h: \"\u{1f600}\"\n  -\r\n\ti:\n";
        let ends = text.char_indices().map(|(at, _)| at);
        for end in ends.clone() {
            let _ = parse(&text[..end]);
            let _ = parse(&text[end..]);
            for with in [
                "\n", ":", "-", "\"", "'", "[", "}", "#", " ", "\t", "ä", ",",
            ] {
                let _ = parse(&format!("{}{with}{}", &text[..end], &text[end..]));
            }
        }
    }
}
