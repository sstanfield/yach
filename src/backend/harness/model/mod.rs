//! How to reach a model.

pub mod chat;
pub mod http;

use serde_json::{Map, Value};

use self::http::Target;

/// A model on a server. Nothing in the code knows a model or a server by its name: what
/// one needs is in these fields.
pub struct Model {
    /// The user's name for it.
    pub name: String,
    pub target: Target,
    /// The server's name for it.
    pub id: String,
    pub key: Option<String>,
    /// Tokens that fit in the context.
    pub context: Option<u64>,
    /// Added to each request, `null` removes a field.
    pub request: Map<String, Value>,
    /// Send its thoughts back to it.
    pub thoughts: bool,
}

impl Model {
    /// The url is the part before `/chat/completions`.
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
            target: Target::parse(url)?,
            id: id.into(),
            key,
            context: None,
            request: Map::new(),
            thoughts: true,
        })
    }
}
