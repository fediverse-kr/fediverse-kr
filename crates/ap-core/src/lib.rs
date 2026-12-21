#![doc = include_str!("../README.md")]
mod context;

use context::{Context, Work};
use json_event_parser::{JsonEvent, SliceJsonParser};
use serde_json::{Map, Value};
use std::collections::HashSet;

pub const AS_CONTEXT: &str = "https://www.w3.org/ns/activitystreams";
pub const AS: &str = "https://www.w3.org/ns/activitystreams#";
pub const PUBLIC: &str = "https://www.w3.org/ns/activitystreams#Public";
pub const MAX_DOCUMENT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    MediaType,
    InvalidJson,
    DuplicateKey,
    InvalidDocument,
    InvalidContext,
    AmbiguousProperty,
    Limit,
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ActivityStreams decode error: {self:?}")
    }
}
impl std::error::Error for DecodeError {}

/// Keep the source for unknown extensions, without accepting its keys as proof.
pub struct Document {
    original: Value,
    fields: Value,
    unresolved: Vec<String>,
}

impl Document {
    /// Decode a representation explicitly obtained as ActivityPub. Bare JSON
    /// responses are accepted only with an explicit AS2 context.
    pub fn decode(bytes: &[u8], media_type: &str) -> Result<Self, DecodeError> {
        let mime = media_type
            .parse::<mime::Mime>()
            .map_err(|_| DecodeError::MediaType)?;
        if bytes.len() > MAX_DOCUMENT_BYTES {
            return Err(DecodeError::Limit);
        }
        check_structure(bytes)?;
        let original: Value =
            serde_json::from_slice(bytes).map_err(|_| DecodeError::InvalidJson)?;
        let root = original.as_object().ok_or(DecodeError::InvalidDocument)?;
        let explicit = values(&original["@context"]).any(context::is_as);
        let profile = mime
            .get_param("profile")
            .map(|v| v.as_str().split_ascii_whitespace().any(|p| p == AS_CONTEXT));
        match mime.essence_str() {
            "application/activity+json" => {}
            "application/ld+json" if profile == Some(true) || (profile.is_none() && explicit) => {}
            "application/json" if explicit => {}
            _ => return Err(DecodeError::MediaType),
        }
        let mut work = Work::default();
        let fields = project(root, &Context::default(), &mut work)?;
        Ok(Self {
            original,
            fields,
            unresolved: work.unresolved,
        })
    }

    pub fn root(&self) -> Node<'_> {
        Node(&self.fields)
    }

    /// Source JSON, including terms this reader does not interpret.
    pub fn original(&self) -> &Value {
        &self.original
    }

    /// Never fetched. Callers decide whether missing extension semantics
    /// matter for their application. Never treat them as proof of identity.
    pub fn unresolved_contexts(&self) -> &[String] {
        &self.unresolved
    }

    pub fn into_fields(self) -> Value {
        self.fields
    }
}

/// Borrowed view; no automatic traversal of remote objects.
#[derive(Clone, Copy)]
pub struct Node<'a>(&'a Value);

impl<'a> Node<'a> {
    pub fn id(self) -> Option<&'a str> {
        self.0["id"].as_str()
    }

    pub fn types(self) -> impl Iterator<Item = &'a str> {
        values(&self.0["type"]).filter_map(Value::as_str)
    }

    pub fn property(self, name: &str) -> Option<&'a Value> {
        self.0.get(context::canonical_term(name))
    }

    pub fn object(self) -> Option<Node<'a>> {
        self.0.get("object").filter(|o| o.is_object()).map(Node)
    }

    pub fn is_public(self) -> bool {
        is_public(self.0)
    }
}

/// Test only normalized, directly addressed recipients, never inherited visibility.
pub fn is_public(fields: &Value) -> bool {
    ["to", "cc"]
        .iter()
        .any(|key| values(&fields[*key]).any(|v| v.as_str() == Some(PUBLIC)))
}

fn values(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(v))
        .iter()
}

// Check before serde_json could collapse duplicate keys or allocate an
// arbitrarily wide tree. Count structure, not characters in long posts.
fn check_structure(bytes: &[u8]) -> Result<(), DecodeError> {
    let mut parser = SliceJsonParser::new(bytes);
    let mut levels = Vec::<HashSet<_>>::new();
    let mut remaining = MAX_DOCUMENT_BYTES / 16;
    loop {
        match parser.parse_next().map_err(|_| DecodeError::InvalidJson)? {
            JsonEvent::Eof => return Ok(()),
            JsonEvent::StartObject | JsonEvent::StartArray => {
                if levels.len() >= 127 {
                    return Err(DecodeError::Limit);
                }
                levels.push(HashSet::new());
            }
            JsonEvent::EndArray | JsonEvent::EndObject => {
                levels.pop();
            }
            JsonEvent::ObjectKey(key) => {
                if !levels
                    .last_mut()
                    .ok_or(DecodeError::InvalidJson)?
                    .insert(key)
                {
                    return Err(DecodeError::DuplicateKey);
                }
            }
            _ => {}
        }
        remaining = remaining.checked_sub(1).ok_or(DecodeError::Limit)?;
    }
}

fn project(
    source: &Map<String, Value>,
    inherited: &Context,
    work: &mut Work,
) -> Result<Value, DecodeError> {
    let local;
    let context = if let Some(value) = source.get("@context") {
        local = inherited.extend(value, work)?;
        &local
    } else {
        inherited
    };
    let mut fields = Map::new();
    for (key, value) in source {
        if key == "@context" {
            continue;
        }
        let property = context.property(key);
        let p = property.as_str();
        work.charge(p.len())?;
        let references = context.expects_id(key, p);
        let projected = match p {
            "type" => map_values(value, |item| {
                if let Some(name) = item.as_str() {
                    let expanded = context.kind(name);
                    work.charge(expanded.len())?;
                    Ok(Value::String(expanded))
                } else {
                    Ok(item.clone())
                }
            })?,
            "actor" | "attributedTo" | "outbox" | "url" | "id" | "href" | "to" | "cc" | "bto"
            | "bcc" | "audience" | "items" | "orderedItems" | "object" | "next" | "first"
            | "icon" | "tag" => {
                let collection = matches!(p, "items" | "orderedItems");
                let list = if collection {
                    unwrap_list(value)?
                } else {
                    value
                };
                let fresh = context.independent_list(key).then(Context::default);
                let child_context = fresh.as_ref().unwrap_or(context);
                let result = map_values(list, |item| {
                    if let Some(iri) = item.as_str() {
                        if !references {
                            // Uncoerced strings are literals, not fetch targets or recipients.
                            return Ok(serde_json::json!({"@value":iri}));
                        }
                        let iri = child_context.reference(iri);
                        work.charge(iri.len())?;
                        return Ok(recipient(p, Value::String(iri)));
                    }
                    let Some(object) = item.as_object() else {
                        return Ok(item.clone());
                    };
                    // A reset discards all inherited definitions. Do not
                    // infer AS semantics from arbitrary unscoped JSON.
                    if fresh.is_some()
                        && !values(&item["@context"]).any(context::is_as)
                        && !(object.len() == 1 && item["@id"].is_string())
                    {
                        return Err(DecodeError::InvalidContext);
                    }
                    let child = project(object, child_context, work)?;
                    if p != "id"
                        && child.as_object().is_some_and(|o| o.len() == 1)
                        && child["id"].is_string()
                    {
                        Ok(recipient(p, child["id"].clone()))
                    } else {
                        Ok(child)
                    }
                })?;
                match p {
                    "items" | "orderedItems" | "tag" if !result.is_null() && !result.is_array() => {
                        Value::Array(vec![result])
                    }
                    _ => result,
                }
            }
            "content" | "published" | "preferredUsername" | "name" => {
                let item = singleton(value);
                match item.get("@value").and_then(Value::as_str) {
                    Some(text) if valid_literal(p, item) => Value::String(text.to_owned()),
                    _ => item.clone(),
                }
            }
            _ => value.clone(),
        };
        let projected = if matches!(
            p,
            "type"
                | "object"
                | "actor"
                | "attributedTo"
                | "outbox"
                | "first"
                | "next"
                | "icon"
                | "url"
                | "href"
        ) {
            into_singleton(projected)
        } else {
            projected
        };
        if fields.insert(property, projected).is_some() {
            return Err(DecodeError::AmbiguousProperty);
        }
    }
    // orderedItems is the list-container form of as:items. Never choose
    // between two competing encodings in the same collection.
    if fields.contains_key("orderedItems") && fields.contains_key("items") {
        return Err(DecodeError::AmbiguousProperty);
    }
    Ok(Value::Object(fields))
}

fn recipient(p: &str, v: Value) -> Value {
    if matches!(p, "to" | "cc" | "bto" | "bcc" | "audience") && v == "Public" {
        Value::String(PUBLIC.into())
    } else {
        v
    }
}

fn unwrap_list(value: &Value) -> Result<&Value, DecodeError> {
    let item = singleton(value);
    for key in ["@list", "@set"] {
        if let Some(list) = item.get(key) {
            if !list.is_array() || !item.as_object().is_some_and(|o| o.len() == 1) {
                return Err(DecodeError::InvalidDocument);
            }
            return Ok(list);
        }
    }
    Ok(value)
}

fn valid_literal(property: &str, item: &Value) -> bool {
    let Some(obj) = item.as_object() else {
        return false;
    };
    if obj.contains_key("@language") && obj.contains_key("@type") {
        return false;
    }
    obj.keys().all(|k| match k.as_str() {
        "@value" => true,
        "@language" => matches!(property, "name" | "content") && item[k].is_string(),
        "@type" => matches!(
            (property, item[k].as_str()),
            (
                "published",
                Some("http://www.w3.org/2001/XMLSchema#dateTime" | "xsd:dateTime")
            ) | (
                _,
                Some("http://www.w3.org/2001/XMLSchema#string" | "xsd:string")
            )
        ),
        _ => false,
    })
}

fn singleton(v: &Value) -> &Value {
    v.as_array().filter(|a| a.len() == 1).map_or(v, |a| &a[0])
}

fn into_singleton(v: Value) -> Value {
    match v {
        Value::Array(mut a) if a.len() == 1 => a.remove(0),
        _ => v,
    }
}

fn map_values(
    v: &Value,
    f: impl FnMut(&Value) -> Result<Value, DecodeError>,
) -> Result<Value, DecodeError> {
    match v.as_array() {
        Some(items) => items
            .iter()
            .map(f)
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        None => {
            let mut f = f;
            f(v)
        }
    }
}
