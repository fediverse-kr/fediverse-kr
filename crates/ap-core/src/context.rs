//! Use Oxigraph's JSON-LD processor for term and prefix resolution without
//! making the remote document an RDF graph. A graph would merge nodes that
//! share an id and discard empty lists, both observable in proof searches.
use super::{values, DecodeError, AS, AS_CONTEXT, MAX_DOCUMENT_BYTES};
use oxjsonld::JsonLdParser;
use oxrdf::{NamedOrBlankNode, Term};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

pub(crate) fn is_as(v: &Value) -> bool {
    matches!(
        v.as_str(),
        Some(AS_CONTEXT | "http://www.w3.org/ns/activitystreams")
    )
}

#[derive(Default)]
pub(crate) struct Work {
    used: usize,
    pub unresolved: Vec<String>,
    seen: HashSet<String>,
}
impl Work {
    pub fn charge(&mut self, cost: usize) -> Result<(), DecodeError> {
        self.used = self.used.saturating_add(cost);
        if self.used > MAX_DOCUMENT_BYTES * 4 {
            return Err(DecodeError::Limit);
        }
        Ok(())
    }

    fn unresolved(&mut self, url: &str) {
        if self.seen.insert(url.to_owned()) {
            self.unresolved.push(url.to_owned());
        }
    }
}

#[derive(Default, Clone)]
pub(crate) struct Context {
    terms: HashMap<String, String>,
    prefixes: HashMap<String, String>,
    id_terms: HashSet<String>,
    independent_lists: HashSet<String>,
    definitions: Vec<Value>,
    weight: usize,
}

// Supported AS2 projection. Unrecognized terms are left intact, never
// promoted to these names by suffix or local-part comparison.
const PROTECTED: &[&str] = &[
    "id",
    "type",
    "Public",
    "actor",
    "attributedTo",
    "object",
    "to",
    "cc",
    "bto",
    "bcc",
    "audience",
    "published",
    "content",
    "preferredUsername",
    "outbox",
    "first",
    "next",
    "items",
    "orderedItems",
    "totalItems",
    "url",
    "href",
    "name",
    "tag",
    "icon",
    "Person",
    "Application",
    "Organization",
    "Service",
    "Group",
    "Note",
    "Create",
    "Link",
    "Announce",
    "OrderedCollection",
    "OrderedCollectionPage",
    "Collection",
    "CollectionPage",
];

impl Context {
    pub fn extend(&self, value: &Value, work: &mut Work) -> Result<Self, DecodeError> {
        // A nested scope copies both source definitions and resolved IRIs.
        work.charge(self.weight)?;
        let mut next = self.clone();
        let mut changed = false;
        for v in values(value) {
            if is_as(v) {
                continue;
            }
            if let Some(url) = v.as_str() {
                // AS2 Core §2.1 fixes the standard vocabulary. Unloaded
                // extensions supply no aliases or values to this projection.
                // Record their URIs for diagnostics; never fetch or trust them.
                work.unresolved(url);
                continue;
            }
            let entry = v.as_object().ok_or(DecodeError::InvalidContext)?;
            if entry.is_empty() {
                continue;
            }
            check_chains(entry)?;
            for (term, def) in entry {
                if term == "xsd" && id(def) != Some("http://www.w3.org/2001/XMLSchema#") {
                    return Err(DecodeError::InvalidContext);
                }
                if term == "@import" || term == "@propagate" || term == "@base" && !def.is_null() {
                    return Err(DecodeError::InvalidContext);
                }
                if term == "as"
                    && !(def.as_str() == Some(AS)
                        || (id(def) == Some(AS) && def["@prefix"] == true))
                {
                    return Err(DecodeError::InvalidContext);
                }
                if PROTECTED.contains(&term.as_str()) && !is_restatement(term, def) {
                    return Err(DecodeError::InvalidContext);
                }
                if matches!(term.as_str(), "items" | "orderedItems") {
                    // JSON-LD 1.1 property-scoped null: only this term's
                    // values start a fresh scope. Sibling properties do not.
                    if def.get("@context").is_some_and(Value::is_null) {
                        next.independent_lists.insert(term.clone());
                    } else {
                        next.independent_lists.remove(term);
                    }
                }
                if matches!(term.as_str(), "http" | "https")
                    || (def.get("@context").is_some() && !next.independent_lists.contains(term))
                    || def.get("@reverse").is_some()
                {
                    return Err(DecodeError::InvalidContext);
                }
            }
            next.weight = next.weight.saturating_add(v.to_string().len());
            next.definitions.push(v.clone());
            changed = true;
        }
        if changed {
            next.compile(work)?;
        }
        Ok(next)
    }

    // Resolve term IRIs through the processor on a *local vocabulary*, not on
    // remote post bodies. Each @type is tied to its position by an absolute
    // subject. No blank node identities from a remote document are trusted.
    fn compile(&mut self, work: &mut Work) -> Result<(), DecodeError> {
        work.charge(self.weight)?;
        let mut standard = json!({"as": AS, "xsd": "http://www.w3.org/2001/XMLSchema#", "id":"@id", "type":"@type"});
        for term in PROTECTED {
            if !matches!(*term, "id" | "type") {
                standard[*term] = Value::String(format!(
                    "as:{}",
                    if *term == "orderedItems" {
                        "items"
                    } else {
                        *term
                    }
                ));
            }
        }
        let mut definitions = vec![standard];
        let mut names = Vec::new();
        let mut mappings = HashMap::new();
        let mut max = AS.len();
        let mut entries = 0usize;
        for definition in &self.definitions {
            for (key, mapping) in definition.as_object().unwrap() {
                // Count earlier definitions too: later scopes can override
                // them but the processor still has to resolve them in order.
                entries += 1;
                max = max.max(id(mapping).map_or(0, str::len));
                if !key.starts_with('@') && mappings.insert(key.as_str(), mapping).is_none() {
                    names.push(key);
                }
            }
            definitions.push(definition.clone());
        }
        // A long prefix used thousands of times must not amplify a small
        // network response into an unbounded in-memory vocabulary.
        // Approximate per-term storage (source, map and probe) as well as
        // IRI amplification before allocating the processor's input.
        work.charge(max.saturating_add(256).saturating_mul(entries))?;
        let mut graph = Vec::new();
        self.terms.clear();
        self.id_terms.clear();
        for (index, key) in names.iter().enumerate() {
            match id(mappings[key.as_str()]) {
                Some("@id") => {
                    self.terms.insert((*key).clone(), "id".into());
                }
                Some("@type") => {
                    self.terms.insert((*key).clone(), "type".into());
                }
                Some(s) if s.starts_with('@') => {}
                _ => {
                    graph.push(json!({"@id":format!("https://vocab.invalid/{index}"),"@type":key}))
                }
            }
        }
        let input = serde_json::to_vec(&json!({"@context":definitions,"@graph":graph}))
            .map_err(|_| DecodeError::InvalidContext)?;
        let mut processor = JsonLdParser::new().for_slice(&input);
        self.prefixes.clear();
        while let Some(result) = processor.next() {
            let quad = result.map_err(|_| DecodeError::InvalidContext)?;
            if self.prefixes.is_empty() {
                self.prefixes.extend(
                    processor
                        .prefixes()
                        .map(|(k, v)| (k.to_owned(), v.to_owned())),
                );
            }
            let (NamedOrBlankNode::NamedNode(subject), Term::NamedNode(object)) =
                (quad.subject, quad.object)
            else {
                continue;
            };
            let index = subject
                .as_str()
                .strip_prefix("https://vocab.invalid/")
                .and_then(|s| s.parse::<usize>().ok())
                .ok_or(DecodeError::InvalidContext)?;
            let name = *names.get(index).ok_or(DecodeError::InvalidContext)?;
            let iri = object.as_str();
            let def = mappings[name.as_str()];
            if def["@type"] == "@id" {
                self.id_terms.insert(name.clone());
            }
            if let Some(property) = iri.strip_prefix(AS) {
                if PROTECTED.contains(&property) && !PROTECTED.contains(&name.as_str()) {
                    let container = def.get("@container");
                    if container.is_some()
                        && !(container == Some(&json!("@set"))
                            || (property == "items" && container == Some(&json!("@list"))))
                    {
                        return Err(DecodeError::InvalidContext);
                    }
                    if let Some(ty) = def.get("@type") {
                        if !(iri_property(property) && ty == "@id"
                            || property == "published" && ty == "xsd:dateTime"
                            || property == "totalItems" && ty == "xsd:nonNegativeInteger")
                        {
                            return Err(DecodeError::InvalidContext);
                        }
                    }
                }
            }
            work.charge(iri.len())?;
            self.terms.insert(name.clone(), iri.to_owned());
        }
        self.weight = self
            .definitions
            .iter()
            .map(|v| v.to_string().len())
            .sum::<usize>()
            + self
                .terms
                .iter()
                .chain(&self.prefixes)
                .map(|(k, v)| k.len() + v.len() + 64)
                .sum::<usize>();
        Ok(())
    }

    pub fn independent_list(&self, key: &str) -> bool {
        self.independent_lists.contains(key)
    }

    pub fn property(&self, key: &str) -> String {
        match key {
            "@id" => "id".into(),
            "@type" => "type".into(),
            "orderedItems" => key.into(),
            _ => self.kind(key),
        }
    }

    pub fn kind(&self, key: &str) -> String {
        let iri = self
            .terms
            .get(key)
            .cloned()
            .unwrap_or_else(|| self.reference(key));
        // Only vocabulary terms in our projection may be shortened. as:id,
        // as:type, as:text etc. are NOT @id, @type or the native text field.
        canonical_term(&iri).to_owned()
    }

    pub fn reference(&self, value: &str) -> String {
        if let Some((prefix, local)) = value.split_once(':') {
            if !local.starts_with("//") {
                if prefix == "as" {
                    return format!("{AS}{local}");
                }
                if let Some(ns) = self.prefixes.get(prefix) {
                    return format!("{ns}{local}");
                }
            }
        }
        value.to_owned()
    }

    // A property alias does not inherit the original term's type coercion.
    // Expanded JSON-LD references must be {"@id": "..."}; only AS2's
    // compact keys and terms explicitly typed @id accept a bare string.
    pub fn expects_id(&self, key: &str, property: &str) -> bool {
        property == "id" || key == property || self.id_terms.contains(key)
    }
}

pub(crate) fn canonical_term(iri: &str) -> &str {
    match iri.strip_prefix(AS) {
        Some(term)
            if !matches!(term, "id" | "type" | "orderedItems") && PROTECTED.contains(&term) =>
        {
            term
        }
        _ => iri,
    }
}

fn id(def: &Value) -> Option<&str> {
    def.as_str().or_else(|| def["@id"].as_str())
}

fn iri_property(term: &str) -> bool {
    matches!(
        term,
        "actor"
            | "attributedTo"
            | "object"
            | "to"
            | "cc"
            | "bto"
            | "bcc"
            | "audience"
            | "outbox"
            | "first"
            | "next"
            | "items"
            | "orderedItems"
            | "url"
            | "href"
            | "tag"
            | "icon"
            | "Public"
    )
}

fn is_restatement(term: &str, def: &Value) -> bool {
    let Some(iri) = id(def) else {
        return false;
    };
    if let Some(mapping) = def.as_object() {
        if mapping.keys().any(|k| match k.as_str() {
            "@id" | "@type" | "@container" | "@protected" => false,
            "@context" => !matches!(term, "items" | "orderedItems") || !def[k].is_null(),
            _ => true,
        }) {
            return false;
        }
    }
    let target = if term == "orderedItems" {
        "items"
    } else {
        term
    };
    let matches_id = match term {
        "id" => iri == "@id",
        "type" => iri == "@type",
        _ => iri.strip_prefix("as:").or_else(|| iri.strip_prefix(AS)) == Some(target),
    };
    let valid_type = match def.get("@type").and_then(Value::as_str) {
        Some("@id") => iri_property(term),
        Some("xsd:dateTime" | "http://www.w3.org/2001/XMLSchema#dateTime") => term == "published",
        Some("xsd:nonNegativeInteger" | "http://www.w3.org/2001/XMLSchema#nonNegativeInteger") => {
            term == "totalItems"
        }
        None => {
            !iri_property(term)
                && !matches!(term, "published" | "totalItems")
                && def.get("@type").is_none()
        }
        _ => false,
    };
    let valid_container = if term == "orderedItems" {
        def["@container"] == "@list"
    } else {
        def.get("@container").is_none()
    };
    matches_id && valid_type && valid_container
}

// The engine recursively resolves terms in an inline definition. Budget
// dependency chains separately from the number of independent entries.
fn check_chains(map: &serde_json::Map<String, Value>) -> Result<(), DecodeError> {
    // Term definitions recurse within one local context, not across later
    // redefinitions. Visit each dependency once, including type coercions.
    fn visit<'a>(
        key: &'a str,
        map: &'a serde_json::Map<String, Value>,
        depths: &mut HashMap<&'a str, usize>,
        level: usize,
    ) -> Result<usize, DecodeError> {
        if level > 32 {
            return Err(DecodeError::Limit);
        }
        if let Some(&depth) = depths.get(key) {
            return if depth == 0 {
                Err(DecodeError::InvalidContext)
            } else {
                Ok(depth)
            };
        }
        let value = &map[key];
        depths.insert(key, 0);
        let mut depth = 1;
        let prefix = key.split_once(':').map(|(p, _)| p);
        for term in [
            id(value),
            value["@type"].as_str(),
            value["@index"].as_str(),
            prefix,
        ]
        .into_iter()
        .flatten()
        {
            if term.starts_with('@') {
                continue;
            }
            let name = term.split_once(':').map_or(term, |(p, _)| p);
            if name != key && map.contains_key(name) {
                depth = depth.max(1 + visit(name, map, depths, level + 1)?);
                if depth > 32 {
                    return Err(DecodeError::Limit);
                }
            }
        }
        depths.insert(key, depth);
        Ok(depth)
    }
    let mut depths = HashMap::new();
    for key in map.keys().filter(|k| !k.starts_with('@')) {
        visit(key, map, &mut depths, 1)?;
    }
    Ok(())
}
