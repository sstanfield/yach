//! How to reach a model.

pub mod chat;
pub mod http;
pub mod responses;

use serde_json::{Map, Value};

use self::http::Target;

/// How many helpers a model has at the same time, if nobody says something else.
pub const PARALLEL: usize = 4;

/// The form of requests and answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Api {
    /// OpenAI chat completions, what most servers have.
    #[default]
    Chat,
    /// OpenAI responses. Its newest models call tools only there.
    Responses,
}

impl Api {
    pub fn path(self) -> &'static str {
        match self {
            Self::Chat => "/chat/completions",
            Self::Responses => "/responses",
        }
    }
}

/// A model on a server. Nothing in the code knows a model or a server by its name: what
/// one needs is in these fields.
#[derive(Clone)]
pub struct Model {
    /// The user's name for it, or `SERVER/ID` for one that is only in the server's list.
    pub name: String,
    /// The name of the entry that says how to reach the server.
    pub server: String,
    pub target: Target,
    pub api: Api,
    /// The server's name for it. Empty as long as the user has to take one.
    pub id: String,
    pub key: Option<String>,
    /// Tokens that fit in the context.
    pub context: Option<u64>,
    /// A size that its server did not take in this session.
    pub refused: Option<u64>,
    /// Added to each request, `null` removes a field.
    pub request: Map<String, Value>,
    /// How much it can think: names, and what each adds to a request.
    pub efforts: Vec<(String, Map<String, Value>)>,
    /// Send its thoughts back to it.
    pub thoughts: bool,
    /// It can see images.
    pub images: bool,
    /// How many helpers may work with it at the same time.
    pub parallel: usize,
}

impl Model {
    /// The url is the part before `/chat/completions` or `/responses`.
    pub fn new(name: &str, url: &str, id: &str, key: Option<String>) -> Result<Self, String> {
        // It becomes a line of a request.
        if key
            .as_ref()
            .is_some_and(|key| !key.bytes().all(|b| b.is_ascii_graphic()))
        {
            return Err(format!(
                "the key for {name:?} has a space or a control character"
            ));
        }
        Ok(Self {
            name: name.into(),
            server: name.into(),
            target: Target::parse(url)?,
            api: Api::default(),
            id: id.into(),
            key,
            context: None,
            refused: None,
            request: Map::new(),
            efforts: Vec::new(),
            thoughts: true,
            images: false,
            parallel: PARALLEL,
        })
    }

    /// What a server says, without its key: some repeat it in their errors. Those go to the
    /// screen, into the session, and as the result of a helper to another server.
    pub fn hide_key(&self, text: &str) -> String {
        match self.key.as_deref() {
            // A shorter one is no secret, but may be in any word.
            Some(key) if key.len() >= 4 => text.replace(key, "[the key]"),
            _ => text.into(),
        }
    }

    /// Where data belongs that only this server understands.
    pub fn home(&self) -> String {
        format!("{}{}", self.target.authority(), self.api.path())
    }

    /// Whether the user wrote it down, and not only its server.
    pub fn is_entry(&self) -> bool {
        self.name == self.server
    }

    pub fn has_server_of(&self, other: &Self) -> bool {
        self.target == other.target && self.key == other.key
    }

    /// Another model of the same server. The size of the context is that of this one only,
    /// unless this is no certain model, or the same one with its full name.
    pub fn other(&self, id: &str, context: Option<u64>) -> Self {
        let own = self.context.filter(|_| self.id.is_empty() || self.id == id);
        Self {
            name: format!("{}/{id}", self.server),
            id: id.into(),
            context: own.or(context),
            ..self.clone()
        }
    }

    pub fn effort(&self, name: &str) -> Option<&Map<String, Value>> {
        let found = self.efforts.iter().find(|(effort, _)| effort == name);
        found.map(|(_, fields)| fields)
    }

    /// The same model, with what this effort adds to a request.
    pub fn with_effort(&self, name: Option<&str>) -> Self {
        let mut model = self.clone();
        for (name, value) in name
            .and_then(|name| self.effort(name))
            .into_iter()
            .flatten()
        {
            match (model.request.get_mut(name), value) {
                // One switch of several, as in `chat_template_kwargs`.
                (Some(Value::Object(old)), Value::Object(new)) => old.extend(new.clone()),
                _ => drop(model.request.insert(name.clone(), value.clone())),
            }
        }
        model
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `NAME/MODEL` can be the model that the entry has anyway.
    #[test]
    fn the_size_belongs_to_a_model() {
        let mut entry = Model::new("local", "http://localhost/v1", "a", None).unwrap();
        entry.context = Some(12_000);
        assert_eq!(entry.other("a", None).context, Some(12_000));
        assert_eq!(entry.other("a", Some(5)).context, Some(12_000));
        assert_eq!(entry.other("b", None).context, None);
        assert_eq!(entry.other("b", Some(5)).context, Some(5));
        entry.id.clear();
        assert_eq!(entry.other("b", None).context, Some(12_000));
    }
}
