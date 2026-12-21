//! Network-independent NodeInfo 2.0 and 2.1 discovery and metadata reading.
//!
//! Based on https://nodeinfo.diaspora.software/protocol.html and its published
//! schemas. NodeInfo is self-reported instance metadata, not identity proof.
//! Callers own HTTP status handling, deadlines, body limits, DNS validation
//! and redirect policy. Only HTTPS URLs accepted by our transport are selected.
use crate::transport::safe_url;
use serde_json::{Map, Value};
use url::Url;

pub const DISCOVERY_PATH: &str = "/.well-known/nodeinfo";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Version {
    V2_0,
    V2_1,
}

impl Version {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::V2_0 => "2.0",
            Self::V2_1 => "2.1",
        }
    }

    pub fn relation(self) -> &'static str {
        match self {
            Self::V2_0 => "http://nodeinfo.diaspora.software/ns/schema/2.0",
            Self::V2_1 => "http://nodeinfo.diaspora.software/ns/schema/2.1",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    UnsupportedVersion,
    MissingLink,
    MalformedLink,
    UnsafeUrl,
    DisallowedLink,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::UnsupportedVersion => "Unsupported NodeInfo document version",
            Self::MissingLink => "No supported NodeInfo discovery link",
            Self::MalformedLink => "Malformed NodeInfo discovery link",
            Self::UnsafeUrl => "Unsafe NodeInfo URL",
            Self::DisallowedLink => "NodeInfo link violates the requested policy",
        })
    }
}

impl std::error::Error for Error {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub version: Version,
    pub url: Url,
}

#[derive(Clone, Copy, Debug)]
pub enum LinkPolicy<'a> {
    /// Public directory reads can follow links to other validated HTTPS hosts.
    /// The homepage is not a NodeInfo endpoint for the directory.
    Public,
    /// Login compatibility checks trust metadata only from the selected origin.
    /// Query-bearing links are not accepted. The caller must forbid redirects.
    SameOrigin(&'a Url),
}

pub fn discovery_url(base: &Url) -> Result<Url, Error> {
    let base = safe_url(base.as_str()).map_err(|_| Error::UnsafeUrl)?;
    base.join(DISCOVERY_PATH).map_err(|_| Error::UnsafeUrl)
}

/// Prefer the highest supported relation, without silently falling back from
/// a malformed, unsafe or disallowed link. Public directory reads keep their
/// historical exception of skipping a homepage link to try the older schema.
/// This validates URL syntax/policy only; DNS checks still precede each request.
pub fn select_link(discovery: &Value, policy: LinkPolicy<'_>) -> Result<Link, Error> {
    let links = discovery["links"].as_array().ok_or(Error::MissingLink)?;
    for version in [Version::V2_1, Version::V2_0] {
        let Some(link) = links
            .iter()
            .find(|link| link["rel"].as_str() == Some(version.relation()))
        else {
            continue;
        };
        let href = link["href"].as_str().ok_or(Error::MalformedLink)?;
        let url = safe_url(href).map_err(|_| Error::UnsafeUrl)?;
        match policy {
            LinkPolicy::Public if url.path() == "/" => continue,
            LinkPolicy::SameOrigin(origin)
                if url.origin() != origin.origin() || url.query().is_some() =>
            {
                return Err(Error::DisallowedLink);
            }
            _ => {}
        }
        return Ok(Link { version, url });
    }
    Err(Error::MissingLink)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Software {
    pub name: Option<String>,
    pub version: Option<String>,
    /// NodeInfo 2.1 additions. These are untrusted text, not approved URLs.
    pub repository: Option<String>,
    pub homepage: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Users {
    pub total: Option<u64>,
    pub active_halfyear: Option<u64>,
    pub active_month: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub users: Users,
    pub local_posts: Option<u64>,
    pub local_comments: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Services {
    pub inbound: Option<Vec<String>>,
    pub outbound: Option<Vec<String>>,
}

/// A tolerant reading of a supported schema version, not a schema validator.
/// Missing and malformed optional values remain unknown rather than becoming
/// zero, false or an empty string. Software-specified metadata is untrusted.
#[derive(Clone, Debug, PartialEq)]
pub struct Document {
    pub schema_version: Version,
    pub software: Software,
    pub open_registrations: Option<bool>,
    pub usage: Usage,
    pub protocols: Option<Vec<String>>,
    pub services: Services,
    pub metadata: Option<Map<String, Value>>,
}

impl Document {
    /// Read an already bounded JSON document. Real-world partial documents
    /// with a supported version can be useful even when fields are absent.
    pub fn parse(value: &Value) -> Result<Self, Error> {
        let schema_version = match value["version"].as_str() {
            Some("2.0") => Version::V2_0,
            Some("2.1") => Version::V2_1,
            _ => return Err(Error::UnsupportedVersion),
        };
        let software = &value["software"];
        let usage = &value["usage"];
        let users = &usage["users"];
        let services = &value["services"];
        Ok(Self {
            schema_version,
            software: Software {
                name: text(&software["name"], 128),
                version: text(&software["version"], 256),
                repository: text(&software["repository"], 2048),
                homepage: text(&software["homepage"], 2048),
            },
            open_registrations: value["openRegistrations"].as_bool(),
            usage: Usage {
                users: Users {
                    total: users["total"].as_u64(),
                    active_halfyear: users["activeHalfyear"].as_u64(),
                    active_month: users["activeMonth"].as_u64(),
                },
                local_posts: usage["localPosts"].as_u64(),
                local_comments: usage["localComments"].as_u64(),
            },
            protocols: text_list(&value["protocols"]),
            services: Services {
                inbound: text_list(&services["inbound"]),
                outbound: text_list(&services["outbound"]),
            },
            metadata: value["metadata"].as_object().cloned(),
        })
    }

    /// Read a non-standard metadata string with the caller's byte limit.
    pub fn metadata_text(&self, key: &str, max_bytes: usize) -> Option<String> {
        text(self.metadata.as_ref()?.get(key)?, max_bytes)
    }
}

fn text(value: &Value, max_bytes: usize) -> Option<String> {
    let value = value.as_str()?.trim();
    (!value.is_empty() && value.len() <= max_bytes && !value.contains('\0'))
        .then(|| value.to_owned())
}

fn text_list(value: &Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|item| text(item, 128))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn base() -> Url {
        safe_url("https://social.example.org/").unwrap()
    }

    fn links(latest: Value, older: Value) -> Value {
        json!({"links":[
            {"rel": Version::V2_0.relation(), "href": older},
            {"rel": Version::V2_1.relation(), "href": latest},
            {"rel": "http://nodeinfo.diaspora.software/ns/schema/3.0",
             "href": "https://social.example.org/future"}
        ]})
    }

    #[test]
    fn discovery_prefers_highest_supported_version_in_either_policy() {
        assert_eq!(
            discovery_url(&base()).unwrap().as_str(),
            "https://social.example.org/.well-known/nodeinfo"
        );
        let data = links(
            json!("https://social.example.org/new"),
            json!("https://social.example.org/old"),
        );
        let origin = base();
        for policy in [LinkPolicy::Public, LinkPolicy::SameOrigin(&origin)] {
            let link = select_link(&data, policy).unwrap();
            assert_eq!(link.version, Version::V2_1);
            assert_eq!(link.url.path(), "/new");
        }
        let only_older = json!({"links":[
            {"rel": Version::V2_0.relation(), "href": "https://social.example.org/old"}
        ]});
        assert_eq!(
            select_link(&only_older, LinkPolicy::Public)
                .unwrap()
                .version,
            Version::V2_0
        );
        assert_eq!(
            select_link(&json!({"links":[]}), LinkPolicy::Public),
            Err(Error::MissingLink)
        );
    }

    #[test]
    fn discovery_does_not_downgrade_unsafe_or_malformed_preferred_links() {
        let older = json!("https://social.example.org/old");
        for invalid in [
            json!("http://social.example.org/new"),
            json!("https://127.0.0.1/new"),
            json!("https://alice@social.example.org/new"),
            json!("/relative"),
            json!("https://social.example.org/new#fragment"),
        ] {
            let data = links(invalid, older.clone());
            assert_eq!(
                select_link(&data, LinkPolicy::Public),
                Err(Error::UnsafeUrl)
            );
            assert_eq!(
                select_link(&data, LinkPolicy::SameOrigin(&base())),
                Err(Error::UnsafeUrl)
            );
        }
        assert_eq!(
            select_link(&links(json!(null), older), LinkPolicy::Public),
            Err(Error::MalformedLink)
        );
    }

    #[test]
    fn directory_and_login_discovery_retain_distinct_trust_policies() {
        let older = json!("https://social.example.org/old");
        for preferred in [
            json!("https://other.example.org/new"),
            json!("https://social.example.org/new?q=1"),
        ] {
            let data = links(preferred, older.clone());
            assert_eq!(
                select_link(&data, LinkPolicy::Public).unwrap().version,
                Version::V2_1
            );
            assert_eq!(
                select_link(&data, LinkPolicy::SameOrigin(&base())),
                Err(Error::DisallowedLink)
            );
        }
        let root = links(json!("https://social.example.org/"), older);
        assert_eq!(
            select_link(&root, LinkPolicy::Public).unwrap().version,
            Version::V2_0
        );
        assert_eq!(
            select_link(&root, LinkPolicy::SameOrigin(&base()))
                .unwrap()
                .version,
            Version::V2_1
        );
    }

    #[test]
    fn parses_typed_document_and_preserves_extension_metadata() {
        let document = Document::parse(&json!({
            "version": "2.1",
            "software": {"name":" example ", "version":"1.2.3",
                "repository":"https://example.org/source", "homepage":"https://example.org"},
            "protocols":["activitypub","custom-extension"],
            "services":{"inbound":[],"outbound":["rss2.0"]},
            "openRegistrations":false,
            "usage":{"users":{"total":0,"activeMonth":17,"activeHalfyear":30},
                "localPosts":42,"localComments":7},
            "metadata":{"nodeName":" Example ", "arbitrary":{"value":true}}
        }))
        .unwrap();
        assert_eq!(document.schema_version, Version::V2_1);
        assert_eq!(document.software.name.as_deref(), Some("example"));
        assert_eq!(document.software.version.as_deref(), Some("1.2.3"));
        assert_eq!(
            document.software.repository.as_deref(),
            Some("https://example.org/source")
        );
        assert_eq!(document.open_registrations, Some(false));
        assert_eq!(document.usage.users.total, Some(0));
        assert_eq!(document.usage.users.active_month, Some(17));
        assert_eq!(document.usage.users.active_halfyear, Some(30));
        assert_eq!(document.usage.local_posts, Some(42));
        assert_eq!(document.usage.local_comments, Some(7));
        assert_eq!(document.protocols.as_ref().unwrap()[1], "custom-extension");
        assert_eq!(document.services.inbound, Some(vec![]));
        assert_eq!(
            document.metadata_text("nodeName", 7).as_deref(),
            Some("Example")
        );
        assert_eq!(document.metadata_text("nodeName", 6), None);
        assert_eq!(document.metadata.unwrap()["arbitrary"]["value"], true);
    }

    #[test]
    fn malformed_fields_are_unknown_and_unsupported_documents_fail() {
        let document = Document::parse(&json!({
            "version":"2.0", "software":{"name":3,"version":"\0"},
            "openRegistrations":"false", "usage":{"users":{"total":-1,"activeMonth":"12"}},
            "protocols":{}, "metadata":false
        }))
        .unwrap();
        assert_eq!(document.schema_version, Version::V2_0);
        assert_eq!(document.software, Software::default());
        assert_eq!(document.open_registrations, None);
        assert_eq!(document.usage, Usage::default());
        assert_eq!(document.protocols, None);
        assert_eq!(document.metadata, None);
        for invalid in [json!(null), json!([]), json!({"version":"3.0"}), json!({})] {
            assert_eq!(Document::parse(&invalid), Err(Error::UnsupportedVersion));
        }
    }
}
