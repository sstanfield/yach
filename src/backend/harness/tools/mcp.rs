//! Tools of MCP servers. What a server says about them is for the model. Whether one needs a
//! yes is up to the user alone.

use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::{Value, json};

use super::shell::kept;
use super::{Intent, Job, Need, Output, Place, Spec, Tool, ToolError, fields};
use crate::backend::harness::image::Image;
use crate::backend::harness::mcp::{Described, Entry, Failure, Servers};
use crate::base64;
use crate::model::ToolKind;

/// The longest name that servers of models take.
const MAX_NAME: usize = 64;

/// The most of a description, in bytes. It is in every request.
const MAX_DESCRIPTION: usize = 4 * 1024;

/// The most of all tools of a server.
const MAX_SERVER: usize = 256 * 1024;

pub struct Remote {
    spec: Spec,
    /// The name that the server knows.
    name: String,
    entry: Arc<Entry>,
    servers: Arc<Servers>,
}

/// The tools of a server that the user wants, always in the same order, and what the user
/// should know about them.
pub fn tools(
    entry: &Entry,
    described: Vec<Described>,
    servers: &Arc<Servers>,
) -> (Vec<Remote>, Vec<String>) {
    let shared = Arc::new(entry.clone());
    let (mut tools, mut warnings) = (Vec::new(), Vec::new());
    let mut known = BTreeSet::new();
    let mut size = 0;
    let mut described = described;
    described.sort_by(|a, b| a.name.cmp(&b.name));
    let there: BTreeSet<_> = described.iter().map(|tool| tool.name.clone()).collect();
    let wanted = entry.tools.iter().flatten().chain(&entry.allow);
    for name in wanted.filter(|name| !there.contains(*name)) {
        warnings.push(format!(
            "the MCP server {:?} has no tool {name:?}",
            entry.name
        ));
    }
    for mut tool in described {
        if entry
            .tools
            .as_ref()
            .is_some_and(|only| !only.contains(&tool.name))
        {
            continue;
        }
        let name = full_name(&entry.name, &tool.name);
        let end = tool.description.floor_char_boundary(MAX_DESCRIPTION);
        tool.description.truncate(end);
        let more = tool.description.len() + tool.input.to_string().len();
        let problem = if !known.insert(name.clone()) {
            "another one has the same name after it was shortened"
        } else if size + more > MAX_SERVER {
            "the descriptions are too long"
        } else {
            size += more;
            tools.push(Remote {
                spec: Spec {
                    name,
                    description: tool.description,
                    input: schema(tool.input),
                    kind: ToolKind::Other,
                },
                name: tool.name,
                entry: Arc::clone(&shared),
                servers: Arc::clone(servers),
            });
            continue;
        };
        warnings.push(format!(
            "the tool {:?} of the MCP server {:?} is not used: {problem}",
            tool.name, entry.name
        ));
    }
    (tools, warnings)
}

/// A name that says where the tool is from, with only what servers of models take.
fn full_name(server: &str, tool: &str) -> String {
    let is_fine = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let tool = tool.chars().map(|c| if is_fine(c) { c } else { '_' });
    let name = format!("mcp__{server}__");
    name.chars().chain(tool).take(MAX_NAME).collect()
}

/// Some servers leave out what others need.
fn schema(input: Value) -> Value {
    let mut fields = match input {
        Value::Object(fields) => fields,
        _ => serde_json::Map::new(),
    };
    fields.insert("type".into(), "object".into());
    if !fields.get("properties").is_some_and(Value::is_object) {
        fields.insert("properties".into(), json!({}));
        // Nothing was said about the arguments, so there can be any.
        fields.entry("additionalProperties").or_insert(true.into());
    }
    fields.into()
}

impl Remote {
    /// As the server has it.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Bytes that it adds to a request, about.
    pub fn size(&self) -> usize {
        let spec = &self.spec;
        spec.name.len() + spec.description.len() + spec.input.to_string().len()
    }

    fn is_allowed(&self) -> bool {
        self.entry.allow.contains(&self.name)
    }
}

impl Tool for Remote {
    fn spec(&self) -> &Spec {
        &self.spec
    }

    fn view(&self, args: &Value, _: &Place) -> Intent {
        Intent {
            // An "always" is about the tool, with any arguments.
            exact: self.spec.name.clone(),
            input: fields(args),
            ..Intent::new(format!("{}: {}", self.entry.name, self.name), Need::Use)
        }
    }

    fn plan(&self, args: &Value, place: &Place) -> Result<Intent, ToolError> {
        let mut intent = self.view(args, place);
        if self.is_allowed() {
            intent.need = Need::Nothing;
        }
        Ok(intent)
    }

    fn run(&self, args: &Value, _: &Intent, job: &Job) -> Result<Output, ToolError> {
        let result = self
            .servers
            .call(&self.entry, job.place, job.cancel, &self.name, args);
        let server = &self.entry.name;
        match result {
            Ok(result) => {
                let (text, images) = text_of(&result, job.place.sees);
                let text = kept(&text, job.place);
                match result.get("isError").and_then(Value::as_bool) {
                    Some(true) => Err(ToolError(text)),
                    _ => Ok(Output {
                        images,
                        ..Output::text(text)
                    }),
                }
            }
            Err(Failure::Cancelled) => Ok(Output {
                text: "[the user stopped it. It may have done a part of its work.]".into(),
                is_stopped: true,
                images: Vec::new(),
            }),
            Err(Failure::Refused(_, why)) => {
                let text = format!("The MCP server {server} refuses this: {why}");
                Err(ToolError(kept(&text, job.place)))
            }
            Err(Failure::NotSent(why)) => Err(ToolError(format!(
                "Not done, the MCP server {server} does not work: {why}."
            ))),
            Err(Failure::Lost(why)) => Err(ToolError(format!(
                "No result from the MCP server {server}: {why}. Nobody knows how much of it was \
                 done, look before you do it again."
            ))),
        }
    }
}

/// What a result has for the model, and the images that it can see.
fn text_of(result: &Value, mut sees: Option<usize>) -> (String, Vec<Image>) {
    let parts = result.get("content").and_then(Value::as_array);
    let mut images: Vec<Image> = Vec::new();
    let mut one = |value: &Value| {
        if value.get("type").and_then(Value::as_str) != Some("image") {
            return part(value);
        }
        let data = value.get("data").and_then(Value::as_str);
        let bytes = data.and_then(base64::decode).unwrap_or_default();
        match Image::new("from the tool".into(), &bytes, sees) {
            Ok(image) => {
                sees = sees.map(|room| room - image.data.len());
                let about = image.about();
                images.push(image);
                about
            }
            Err(why) => format!("[An image was left out: {}.]", why.text()),
        }
    };
    let texts: Vec<String> = parts.into_iter().flatten().map(&mut one).collect();
    let text = match result.get("structuredContent") {
        // It should be in the text too, but some leave that out.
        Some(data) if texts.is_empty() => data.to_string(),
        _ if texts.is_empty() => "[no output]".into(),
        _ => texts.join("\n"),
    };
    (text, images)
}

fn part(part: &Value) -> String {
    let text = |value: &Value, name: &str| {
        let text = value.get(name).and_then(Value::as_str);
        text.unwrap_or_default().to_string()
    };
    let left_out = |what: &str, value: &Value, data: &str| {
        let bytes = text(value, data).len() / 4 * 3;
        let kind = text(value, "mimeType");
        format!("[{what} was left out: {kind}, {bytes} bytes. Only text can be used here.]")
    };
    match text(part, "type").as_str() {
        "text" => text(part, "text"),
        "audio" => left_out("A sound", part, "data"),
        "resource_link" => {
            let (name, about) = (text(part, "name"), text(part, "description"));
            format!("[A link: {} {name} {about}]", text(part, "uri"))
        }
        "resource" => match part.get("resource") {
            Some(resource) if resource.get("text").is_some() => {
                format!("[{}]\n{}", text(resource, "uri"), text(resource, "text"))
            }
            Some(resource) => left_out("A file", resource, "blob"),
            None => "[An empty resource.]".into(),
        },
        other => format!("[A part of the unknown type {other:?} was left out.]"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One that is too long is left out, and only that one.
    #[test]
    fn a_huge_tool() {
        let one = |name: &str, size: usize| Described {
            name: name.into(),
            description: "d".into(),
            input: json!({"properties": {"x": {"description": "y".repeat(size)}}}),
        };
        let described = vec![one("a", 300_000), one("b", 1), one("c", 1)];
        let entry = Entry::new("s", Vec::new());
        let (tools, warnings) = super::tools(&entry, described, &Arc::new(Servers::new()));
        let names: Vec<_> = tools.iter().map(Remote::name).collect();
        assert_eq!((names, warnings.len()), (vec!["b", "c"], 1));
    }

    #[test]
    fn names_and_choices() {
        let describe = |name: &str| Described {
            name: name.into(),
            description: "d".repeat(5000),
            input: Value::Null,
        };
        let long = "x".repeat(100);
        let names = ["b.c/d", "a", &long, &format!("{long}y"), "b_c_d"];
        let mut entry = Entry::new("s", Vec::new());
        let servers = Arc::new(Servers::new());
        let get = |entry: &Entry| {
            let (tools, warnings) = super::tools(entry, names.map(describe).into(), &servers);
            let names: Vec<_> = tools.iter().map(|t| t.spec.name.clone()).collect();
            (tools, names, warnings)
        };
        let (tools, names, warnings) = get(&entry);
        let cut = format!("mcp__s__{}", "x".repeat(56));
        assert_eq!(names, ["mcp__s__a", "mcp__s__b_c_d", &cut]);
        assert_eq!(warnings.len(), 2);
        assert_eq!(tools[0].spec.description.len(), MAX_DESCRIPTION);
        assert_eq!(
            tools[0].spec.input,
            json!({"type": "object", "properties": {}, "additionalProperties": true})
        );

        entry.tools = Some(vec!["a".into(), "gone".into()]);
        entry.allow = vec!["a".into()];
        let (tools, names, warnings) = get(&entry);
        assert_eq!(names, ["mcp__s__a"]);
        assert!(tools[0].is_allowed() && warnings.len() == 1, "{warnings:?}");
    }

    #[test]
    fn results_as_text() {
        for (result, expected) in [
            (
                json!({"content": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}],
                "structuredContent": {"x": 1}}),
                "a\nb",
            ),
            (
                json!({"content": [], "structuredContent": {"x": 1}}),
                r#"{"x":1}"#,
            ),
            (json!({}), "[no output]"),
            (
                json!({"content": [{"type": "image", "mimeType": "image/png", "data": "AAAAAAAA"}]}),
                "[An image was left out: it is no PNG, JPEG, GIF or WebP.]",
            ),
            (
                json!({"content": [{"type": "resource", "resource": {"uri": "u", "text": "t"}}]}),
                "[u]\nt",
            ),
            (
                json!({"content": [{"type": "resource_link", "uri": "u", "name": "n"}]}),
                "[A link: u n ]",
            ),
            (
                json!({"content": [{"type": 3}, 4]}),
                "[A part of the unknown type \"\" was left out.]\n[A part of the unknown type \"\" was left out.]",
            ),
        ] {
            assert_eq!(text_of(&result, Some(100)), (expected.into(), Vec::new()));
        }
        let data = base64::encode(b"\x89PNG\r\n\x1a\n1234");
        let image = json!({"type": "image", "mimeType": "text/html", "data": data});
        let result = json!({"content": [image, {"type": "text", "text": "a"}, image]});
        let (text, images) = text_of(&result, Some(30));
        assert_eq!((images.len(), images[0].mime.as_str()), (1, "image/png"));
        assert!(text.contains("It follows.]\na\n[An image was left out: there are too many"));
        assert!(text_of(&result, None).1.is_empty());
    }
}
