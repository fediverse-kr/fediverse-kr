use super::{
    fetch_budget::FetchBudget,
    transport::{safe_url, FederationTransport},
    webfinger::AccountHandle,
    FederationError, ResolvedActor,
};
use chrono::{DateTime, Duration, Utc};
use serde_json::Value;
use std::collections::HashSet;
use url::Url;

pub use ap_core::PUBLIC;
// Parsing is CPU work on untrusted documents. A timed-out caller must not
// free its slot while the blocking task is still holding the input.
async fn parse_bounded<T: Send + 'static>(
    parse: impl FnOnce() -> Result<T, FederationError> + Send + 'static,
) -> Result<T, FederationError> {
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(3);
    let permit = SLOTS
        .acquire()
        .await
        .map_err(|_| FederationError::ScanLimitReached)?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        parse()
    })
    .await
    .map_err(|_| FederationError::InvalidActivityDocument)?
}

pub(super) async fn read_document<T: FederationTransport>(
    transport: &T,
    budget: &mut FetchBudget,
    url: &Url,
) -> Result<Value, FederationError> {
    let raw = budget.get(transport, url).await?;
    parse_bounded(move || {
        let doc = ap_core::Document::decode(
            &raw.bytes,
            raw.media_type
                .as_deref()
                .ok_or(FederationError::InvalidActivityDocument)?,
        )
        .map_err(|e| match e {
            ap_core::DecodeError::Limit => FederationError::ScanLimitReached,
            ap_core::DecodeError::InvalidContext => FederationError::UnsupportedContext,
            _ => FederationError::InvalidActivityDocument,
        })?;
        Ok(doc.into_fields())
    })
    .await
}

pub const MAX_CHALLENGE_AGE_MINUTES: i64 = 30;
pub const MAX_PAGES: usize = 3;

pub(super) async fn fetch_actor<T: FederationTransport>(
    transport: &T,
    budget: &mut FetchBudget,
    account: &AccountHandle,
    actor_url: &Url,
) -> Result<ResolvedActor, FederationError> {
    let json = read_document(transport, budget, actor_url).await?;
    if json["id"].as_str() != Some(actor_url.as_str())
        || !matches!(
            json["type"].as_str(),
            Some("Person" | "Service" | "Application" | "Organization" | "Group")
        )
        || !json["preferredUsername"]
            .as_str()
            .is_some_and(|name| name.eq_ignore_ascii_case(&account.username))
    {
        return Err(FederationError::InvalidActor);
    }
    let outbox = json["outbox"]
        .as_str()
        .ok_or(FederationError::InvalidActor)?;
    same_origin_url(outbox, actor_url)?;
    let name = json["name"]
        .as_str()
        .filter(|name| name.len() <= 1024)
        .map(str::to_owned);
    let profile_url = json["url"]
        .as_str()
        .and_then(|url| safe_url(url).ok())
        .map(|url| url.to_string());
    Ok(ResolvedActor {
        id: actor_url.to_string(),
        handle: account.display(),
        name,
        published: parse_date(&json["published"]),
        outbox: outbox.to_owned(),
        profile_url,
        media: super::profile::parse(&json),
    })
}

pub fn validate_challenge(
    code: &str,
    issued_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<(), FederationError> {
    if !(20..=128).contains(&code.len()) || !code.bytes().all(token_byte) {
        return Err(FederationError::InvalidChallenge);
    }
    if issued_at > now || now - issued_at >= Duration::minutes(MAX_CHALLENGE_AGE_MINUTES) {
        return Err(FederationError::ChallengeExpired);
    }
    Ok(())
}

pub(super) async fn find_public_proof<T: FederationTransport>(
    transport: &T,
    budget: &mut FetchBudget,
    actor: &ResolvedActor,
    code: &str,
    issued_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<String, FederationError> {
    let actor_url = safe_url(&actor.id)?;
    let outbox_url = same_origin_url(&actor.outbox, &actor_url)?;
    let mut page = read_document(transport, budget, &outbox_url).await?;
    let mut seen = HashSet::from([outbox_url.to_string()]);
    let mut scanned = 0;
    let mut dereferences = 0;
    let recent_item_limit = budget.recent_item_limit();
    for page_index in 0..MAX_PAGES {
        if !is_collection(&page) {
            return Err(FederationError::InvalidOutbox);
        }
        let items = collection_items(&page);
        if let Some(items) = items {
            for item in items {
                if scanned >= recent_item_limit {
                    return Err(FederationError::ScanLimitReached);
                }
                scanned += 1;
                let mut item =
                    dereference(transport, budget, item, &actor_url, &mut dereferences).await?;
                if item["type"] == "Create" {
                    // An Announce or another person's Create is never proof.
                    if !exact_actor(&item["actor"], &actor.id) {
                        continue;
                    }
                    let object = dereference(
                        transport,
                        budget,
                        &item["object"],
                        &actor_url,
                        &mut dereferences,
                    )
                    .await?;
                    item["object"] = object;
                }
                if let Some(post_id) = matching_note(&item, actor, code, issued_at, now).await? {
                    return Ok(post_id);
                }
            }
        }
        let Some(next) = next_page(&page) else {
            return if items.is_some() {
                Err(FederationError::ProofNotFound)
            } else {
                Err(FederationError::InvalidOutbox)
            };
        };
        // A truncated search is not a completed miss and cannot trigger native
        // discovery. Still reject invalid/cyclic continuation references, but
        // do not fetch another page after the requested item window.
        if scanned >= recent_item_limit {
            page_target(&actor_url, &seen, next)?;
            return Err(FederationError::ScanLimitReached);
        }
        if page_index + 1 >= MAX_PAGES {
            return Err(FederationError::ScanLimitReached);
        }
        page = follow_page(transport, budget, &actor_url, &mut seen, next).await?;
    }
    Err(FederationError::ScanLimitReached)
}

// Keep the first-page and continuation policy identical in the public
// diagnostic and the proof search. Never rewrite a supplied HTTP link.
fn next_page(page: &Value) -> Option<&Value> {
    let items = collection_items(page);
    let first = page.get("first").filter(|v| !v.is_null());
    if items.is_none() || (items.is_some_and(<[Value]>::is_empty) && first.is_some()) {
        first
    } else {
        page.get("next").filter(|v| !v.is_null())
    }
}

async fn follow_page<T: FederationTransport>(
    transport: &T,
    budget: &mut FetchBudget,
    actor_url: &Url,
    seen: &mut HashSet<String>,
    value: &Value,
) -> Result<Value, FederationError> {
    let Some(url) = page_target(actor_url, seen, value)? else {
        return Ok(value.clone());
    };
    seen.insert(url.to_string());
    read_document(transport, budget, &url).await
}

// A collection and its ?page=... representation may share the same id.
// Check the address we would request, not the id in the response.
fn page_target(
    actor_url: &Url,
    seen: &HashSet<String>,
    value: &Value,
) -> Result<Option<Url>, FederationError> {
    if value.is_object() && collection_items(value).is_some() {
        return Ok(None);
    }
    let href = link_id(value).ok_or(FederationError::InvalidOutbox)?;
    let url = same_origin_url(href, actor_url)?;
    if seen.contains(url.as_str()) {
        return Err(FederationError::PageCycle);
    }
    Ok(Some(url))
}

fn is_collection(page: &Value) -> bool {
    matches!(
        page["type"].as_str(),
        Some("OrderedCollection" | "OrderedCollectionPage" | "Collection" | "CollectionPage")
    )
}

fn collection_items(page: &Value) -> Option<&[Value]> {
    match page.get("orderedItems").or_else(|| page.get("items")) {
        Some(items) => items.as_array().map(Vec::as_slice),
        // Some compact serializers omit the empty array. A missing or
        // malformed list alone is NOT a completed search.
        None if page["totalItems"].as_u64() == Some(0) => Some(&[]),
        None => None,
    }
}

async fn dereference<T: FederationTransport>(
    transport: &T,
    budget: &mut FetchBudget,
    item: &Value,
    origin: &Url,
    count: &mut usize,
) -> Result<Value, FederationError> {
    if item.is_object() && item["type"] != "Link" {
        return Ok(item.clone());
    }
    let Some(href) = link_id(item) else {
        return Ok(Value::Null);
    };
    let url = same_origin_url(href, origin)?;
    // Each proof item can dereference at most the entry and its Create
    // object. The item window and the shared fetch budget bound these reads.
    *count += 1;
    let object = read_document(transport, budget, &url).await?;
    if object["id"].as_str() != Some(url.as_str()) {
        return Err(FederationError::InvalidOutbox);
    }
    Ok(object)
}

pub(super) async fn matching_note(
    item: &Value,
    actor: &ResolvedActor,
    code: &str,
    issued_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<Option<String>, FederationError> {
    let Some((post_id, content)) = proof_candidate(item, actor, issued_at, now) else {
        return Ok(None);
    };
    let matched = proof_text::matches(content, code).await?;
    Ok(matched.then(|| post_id.to_owned()))
}

fn proof_candidate<'a>(
    item: &'a Value,
    actor: &ResolvedActor,
    issued_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Option<(&'a str, &'a str)> {
    let note = match item["type"].as_str()? {
        "Create" if exact_actor(&item["actor"], &actor.id) => &item["object"],
        "Note" => item,
        _ => return None,
    };
    if note["type"] != "Note"
        || !exact_actor(&note["attributedTo"], &actor.id)
        || !ap_core::is_public(note)
    {
        return None;
    }
    let post_id = note["id"].as_str()?;
    let actor_url = safe_url(&actor.id).ok()?;
    same_origin_url(post_id, &actor_url).ok()?;
    let published = parse_date(&note["published"])?;
    if published < issued_at || published > now {
        return None;
    }
    Some((post_id, note["content"].as_str()?))
}

fn same_origin_url(value: &str, origin: &Url) -> Result<Url, FederationError> {
    let url = safe_url(value)?;
    if url.origin() != origin.origin() || url.as_str() != value {
        return Err(FederationError::UnsafeUrl);
    }
    Ok(url)
}
fn link_id(value: &Value) -> Option<&str> {
    value
        .as_str()
        .or_else(|| value["href"].as_str())
        .or_else(|| value["id"].as_str())
}
fn exact_actor(value: &Value, expected: &str) -> bool {
    value.as_str() == Some(expected)
        || value
            .as_array()
            .is_some_and(|values| values.len() == 1 && values[0].as_str() == Some(expected))
}
fn parse_date(value: &Value) -> Option<DateTime<Utc>> {
    let date = DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()?
        .with_timezone(&Utc);
    (date <= Utc::now()).then_some(date)
}
fn token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}
pub(super) fn contains_code(text: &str, code: &str) -> bool {
    text.match_indices(code).any(|(start, matched)| {
        let end = start + matched.len();
        (start == 0 || !token_byte(text.as_bytes()[start - 1]))
            && (end == text.len() || !token_byte(text.as_bytes()[end]))
    })
}
mod proof_text;
#[cfg(test)]
use proof_text::visible_text;

#[cfg(test)]
#[path = "public_read.rs"]
mod public_read;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        transport::{fixture_ap_document, DocumentFuture, JsonFuture},
        FederationClient, DEFAULT_RECENT_ITEM_LIMIT,
    };
    use serde_json::json;
    use std::{collections::HashMap, sync::Mutex};

    // Exercise the same normalization step for the direct note fixtures.
    async fn matching_fixture_note(
        item: &Value,
        actor: &ResolvedActor,
        code: &str,
        issued_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Option<String> {
        let doc =
            ap_core::Document::decode(&serde_json::to_vec(item).ok()?, "application/activity+json")
                .ok()?;
        super::matching_note(&doc.into_fields(), actor, code, issued_at, now)
            .await
            .unwrap()
    }

    const CODE: &str = "fedkr-proof-0123456789abcdef0123456789abcdef";
    const ACTOR: &str = "https://social.example.com/users/alice";
    const OUTBOX: &str = "https://social.example.com/users/alice/outbox";
    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-09-12T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }
    fn actor() -> ResolvedActor {
        ResolvedActor {
            id: ACTOR.into(),
            handle: "@alice@social.example.com".into(),
            name: Some("Alice".into()),
            published: None,
            outbox: OUTBOX.into(),
            profile_url: None,
            media: Default::default(),
        }
    }
    fn note() -> Value {
        json!({"type":"Note","id":"https://social.example.com/notes/123", "attributedTo":ACTOR,
        "to":[PUBLIC], "published":"2026-09-12T11:59:30Z", "content":format!("<p>인증합니다: {CODE}</p>")})
    }
    fn issued() -> DateTime<Utc> {
        now() - Duration::minutes(1)
    }
    struct FakeTransport {
        docs: HashMap<String, Value>,
        calls: Mutex<Vec<(String, bool)>>,
    }
    impl FakeTransport {
        fn new(outbox: Value) -> Self {
            let account = AccountHandle::parse("alice@social.example.com").unwrap();
            Self {
                calls: Mutex::new(vec![]),
                docs: HashMap::from([
                    (
                        account.lookup_url().to_string(),
                        json!({"subject":"acct:alice@social.example.com", "links":[{"rel":"self","type":"application/activity+json","href":ACTOR}]}),
                    ),
                    (
                        ACTOR.into(),
                        json!({"id":ACTOR,"type":"Person","preferredUsername":"alice", "name":"Alice", "outbox":OUTBOX, "published":"2000-01-01T00:00:00Z"}),
                    ),
                    (OUTBOX.into(), outbox),
                ]),
            }
        }
    }
    impl FederationTransport for FakeTransport {
        fn get_ap_document<'a>(
            &'a self,
            url: &'a Url,
            signed: bool,
            max_bytes: usize,
        ) -> DocumentFuture<'a> {
            Box::pin(async move {
                fixture_ap_document(url, &self.get_json(url, signed).await?, max_bytes)
            })
        }
        fn post_json<'a>(&'a self, url: &'a Url, _: &'a Value) -> JsonFuture<'a> {
            // This AP-only fixture explicitly models unsupported native APIs.
            self.get_json(url, false)
        }
        fn get_json<'a>(&'a self, url: &'a Url, signed: bool) -> JsonFuture<'a> {
            Box::pin(async move {
                self.calls.lock().unwrap().push((url.to_string(), signed));
                self.docs
                    .get(url.as_str())
                    .cloned()
                    .ok_or(FederationError::HttpStatus(404))
            })
        }
    }

    #[tokio::test]
    async fn resolves_account_and_verifies_fresh_public_create_without_network() {
        let transport = FakeTransport::new(
            json!({"type":"OrderedCollection", "orderedItems":[{"type":"Create","actor":ACTOR,"object":note()}]}),
        );
        let client = FederationClient::new(transport);
        let resolved = client
            .resolve_account("alice@social.example.com")
            .await
            .unwrap();
        assert_eq!(resolved.id, ACTOR);
        assert_eq!(
            resolved.published,
            Some(
                DateTime::parse_from_rfc3339("2000-01-01T00:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc)
            )
        );
        let proof = client
            .verify_public_post_at(&resolved, CODE, issued(), now())
            .await
            .unwrap();
        assert_eq!(proof.actor().id, ACTOR);
        assert_eq!(proof.post_id(), "https://social.example.com/notes/123");
        assert_eq!(proof.verified_at(), now());
        for (url, signed) in client.transport.calls.lock().unwrap().iter() {
            assert_eq!(*signed, !url.contains(".well-known/webfinger"));
        }
    }

    #[tokio::test]
    async fn reads_actor_and_embedded_aliases_without_fetching_extension_contexts() {
        let mut transport = FakeTransport::new(json!({
            "@context":[ap_core::AS_CONTEXT, {"stream":ap_core::AS, "post":"stream:Note",
                "by":{"@id":"stream:attributedTo","@type":"@id"}}],
            "type":"OrderedCollection",
            "orderedItems":{"@list":[{"type":"Create","actor":{"@id":ACTOR},"object":{
                "@id":"https://social.example.com/notes/alias","@type":"post",
                "by": ACTOR, "to":"stream:Public","published":"2026-09-12T11:59:30Z",
                "content":CODE,"unknown":"x".repeat(400_000)
            }}]}
        }));
        transport.docs.insert(
            ACTOR.into(),
            json!({
                "@context":[ap_core::AS_CONTEXT, "https://w3id.org/security/multikey/v1",
                    {"user":"as:preferredUsername", "posts":{"@id":"as:outbox","@type":"@id"},
                    "toot":"http://joinmastodon.org/ns#","Emoji":"toot:Emoji"}],
                "@id":ACTOR,"@type":"as:Person","user":"alice","posts":OUTBOX,
                "published":"2000-01-01T00:00:00Z",
                "tag":[{"@context":"https://ext.example.org/sticker","type":"Emoji",
                    "name":":cat:","icon":{"url":"https://social.example.com/cat.png"}}]
            }),
        );
        let client = FederationClient::new(transport);
        let proof = client
            .verify_public_post_at(&actor(), CODE, issued(), now())
            .await
            .unwrap();
        assert_eq!(proof.post_id(), "https://social.example.com/notes/alias");
        assert_eq!(proof.actor().media.emojis[0].0, "cat");
        assert_eq!(client.transport.calls.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn fetched_objects_do_not_inherit_outbox_aliases() {
        let mut transport = FakeTransport::new(json!({
            "@context":[ap_core::AS_CONTEXT, {"outer":ap_core::AS}],
            "type":"OrderedCollection","orderedItems":["https://social.example.com/notes/123"]
        }));
        let mut separate = note();
        separate["@context"] = json!(ap_core::AS_CONTEXT);
        separate["to"] = json!("outer:Public");
        transport
            .docs
            .insert("https://social.example.com/notes/123".into(), separate);
        let result = find_public_proof(
            &transport,
            &mut FetchBudget::new(DEFAULT_RECENT_ITEM_LIMIT),
            &actor(),
            CODE,
            issued(),
            now(),
        )
        .await;
        assert_eq!(result, Err(FederationError::ProofNotFound));
        assert_eq!(transport.calls.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn follows_bounded_first_page_and_note_references() {
        let mut transport = FakeTransport::new(
            json!({"type":"OrderedCollection", "first":format!("{OUTBOX}?page=true")}),
        );
        transport.docs.insert(format!("{OUTBOX}?page=true"), json!({"type":"OrderedCollectionPage", "orderedItems":["https://social.example.com/notes/123"]}));
        transport
            .docs
            .insert("https://social.example.com/notes/123".into(), note());
        let client = FederationClient::new(transport);
        assert!(client
            .verify_public_post_at(&actor(), CODE, issued(), now())
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn accepts_inline_first_page_but_rejects_cycles_and_cross_origin_pages() {
        let transport = FakeTransport::new(
            json!({"type":"OrderedCollection", "first":{"type":"OrderedCollectionPage","orderedItems":[note()]}}),
        );
        assert!(FederationClient::new(transport)
            .verify_public_post_at(&actor(), CODE, issued(), now())
            .await
            .is_ok());
        let transport = FakeTransport::new(
            json!({"type":"OrderedCollection", "orderedItems":[], "next":OUTBOX}),
        );
        assert!(matches!(
            FederationClient::new(transport)
                .verify_public_post_at(&actor(), CODE, issued(), now())
                .await,
            Err(FederationError::PageCycle)
        ));
        let transport = FakeTransport::new(
            json!({"type":"OrderedCollection", "first":"https://evil.example.com/page"}),
        );
        assert!(matches!(
            FederationClient::new(transport)
                .verify_public_post_at(&actor(), CODE, issued(), now())
                .await,
            Err(FederationError::UnsafeUrl)
        ));
    }

    #[tokio::test]
    async fn refuses_other_authors_private_stale_future_boosted_or_attribute_only_proofs() {
        assert!(
            matching_fixture_note(&note(), &actor(), CODE, issued(), now())
                .await
                .is_some()
        );
        for (field, value) in [
            (
                "attributedTo",
                json!("https://social.example.com/users/bob"),
            ),
            (
                "attributedTo",
                json!([ACTOR, "https://social.example.com/users/bob"]),
            ),
            ("id", json!("https://evil.example.com/notes/123")),
            (
                "to",
                json!(["https://social.example.com/users/alice/followers"]),
            ),
            ("published", json!("2026-09-11T00:00:00Z")),
            ("published", json!("2026-09-13T00:00:00Z")),
            ("published", Value::Null),
            (
                "content",
                json!(format!("<a href='https://example.com/{CODE}'>link</a>")),
            ),
            ("content", json!(format!("<script>{CODE}</script>"))),
            ("content", json!(format!("<span hidden>{CODE}</span>"))),
            ("content", json!(format!("prefix{CODE}suffix"))),
        ] {
            let mut invalid = note();
            invalid[field] = value;
            assert!(
                matching_fixture_note(&invalid, &actor(), CODE, issued(), now())
                    .await
                    .is_none(),
                "accepted {field}"
            );
        }
        for item in [
            json!({"type":"Announce","actor":ACTOR,"object":note()}),
            json!({"type":"Create","actor":"https://social.example.com/users/bob","object":note()}),
        ] {
            assert!(
                matching_fixture_note(&item, &actor(), CODE, issued(), now())
                    .await
                    .is_none()
            );
        }
        let mut cc = note();
        cc["to"] = json!([]);
        cc["cc"] = json!([PUBLIC]);
        assert!(matching_fixture_note(&cc, &actor(), CODE, issued(), now())
            .await
            .is_some());
    }

    #[tokio::test]
    async fn accepts_only_exact_compacted_public_audience_forms() {
        const FOLLOWERS: &str = "https://social.example.com/users/alice/followers";
        for (to, cc) in [
            (json!("as:Public"), json!(FOLLOWERS)),
            (json!(["as:Public"]), json!([])),
            (json!([]), json!(["Public"])),
            (json!("Public"), Value::Null),
            (json!(PUBLIC), Value::Null),
        ] {
            let mut public = note();
            public["to"] = to.clone();
            public["cc"] = cc.clone();
            assert!(
                matching_fixture_note(&public, &actor(), CODE, issued(), now())
                    .await
                    .is_some(),
                "rejected to={to} cc={cc}"
            );
        }
        for audience in [
            json!("as:public"),
            json!("as:Public "),
            json!("https://example.com/as:Public"),
            json!(["public", " Public"]),
            json!(FOLLOWERS),
            json!([FOLLOWERS]),
        ] {
            for field in ["to", "cc"] {
                let mut private = note();
                private["to"] = json!([]);
                private[field] = audience.clone();
                assert!(
                    matching_fixture_note(&private, &actor(), CODE, issued(), now())
                        .await
                        .is_none(),
                    "accepted {field}={audience}"
                );
            }
        }
    }

    #[tokio::test]
    async fn verifies_compacted_as_public_note_from_fedify_outbox() {
        let transport = FakeTransport::new(json!({"type":"OrderedCollection", "orderedItems":[{
            "type":"Note","id":"https://social.example.com/notes/01a29008",
            "attributedTo":ACTOR,"to":"as:Public",
            "cc":"https://social.example.com/users/alice/followers",
            "published":"2026-09-12T11:59:30Z",
            "content":format!("fediverse.kr 계정 소유 인증<br>{CODE}")}]}));
        let proof = FederationClient::new(transport)
            .verify_public_post_at(&actor(), CODE, issued(), now())
            .await
            .unwrap();
        assert_eq!(proof.post_id(), "https://social.example.com/notes/01a29008");
    }

    #[test]
    fn code_validation_and_html_entity_handling_are_deterministic() {
        assert!(validate_challenge(CODE, issued(), now()).is_ok());
        assert_eq!(
            validate_challenge("short", issued(), now()),
            Err(FederationError::InvalidChallenge)
        );
        assert_eq!(
            validate_challenge(CODE, now() - Duration::minutes(30), now()),
            Err(FederationError::ChallengeExpired)
        );
        assert_eq!(
            validate_challenge(CODE, now() + Duration::seconds(1), now()),
            Err(FederationError::ChallengeExpired)
        );
        assert!(contains_code(
            &visible_text(&format!("<p>&quot;{CODE}&quot;</p>")).unwrap(),
            CODE
        ));
        assert!(!contains_code(
            &visible_text(&format!("<!-- {CODE} -->")).unwrap(),
            CODE
        ));
    }

    #[tokio::test]
    async fn fresh_resolution_rejects_spoofed_actor_or_webfinger_subject() {
        let mut transport =
            FakeTransport::new(json!({"type":"OrderedCollection", "orderedItems":[note()]}));
        transport.docs.get_mut(ACTOR).unwrap()["id"] =
            json!("https://social.example.com/users/bob");
        assert!(matches!(
            FederationClient::new(transport)
                .resolve_account("alice@social.example.com")
                .await,
            Err(FederationError::InvalidActor)
        ));
        let mut transport =
            FakeTransport::new(json!({"type":"OrderedCollection", "orderedItems":[note()]}));
        let lookup = AccountHandle::parse("alice@social.example.com")
            .unwrap()
            .lookup_url();
        transport.docs.get_mut(lookup.as_str()).unwrap()["subject"] =
            json!("acct:bob@social.example.com");
        assert!(matches!(
            FederationClient::new(transport)
                .resolve_account("alice@social.example.com")
                .await,
            Err(FederationError::InvalidWebFinger)
        ));
    }

    #[tokio::test]
    async fn item_limit_and_no_proof_are_not_false_successes() {
        let mut old = note();
        old["published"] = json!("2025-01-01T00:00:00Z");
        assert_eq!(DEFAULT_RECENT_ITEM_LIMIT.get(), 10);
        let mut items = vec![old.clone(); 9];
        items.push(note());
        let transport =
            FakeTransport::new(json!({"type":"OrderedCollection", "orderedItems":items}));
        assert!(FederationClient::new(transport)
            .verify_public_post_at(&actor(), CODE, issued(), now())
            .await
            .is_ok());

        let mut items = vec![old; 10];
        items.push(note());
        let transport =
            FakeTransport::new(json!({"type":"OrderedCollection", "orderedItems":items}));
        let client = FederationClient::new(transport);
        assert!(matches!(
            client
                .verify_public_post_at(&actor(), CODE, issued(), now())
                .await,
            Err(FederationError::ScanLimitReached)
        ));
        assert_eq!(client.transport.calls.lock().unwrap().len(), 3);
        let transport = FakeTransport::new(json!({"type":"OrderedCollection", "orderedItems":[]}));
        assert!(matches!(
            FederationClient::new(transport)
                .verify_public_post_at(&actor(), CODE, issued(), now())
                .await,
            Err(FederationError::ProofNotFound)
        ));
    }

    #[tokio::test]
    async fn custom_item_window_stops_before_fetching_a_continuation() {
        let mut old = note();
        old["published"] = json!("2025-01-01T00:00:00Z");
        let page_url = format!("{OUTBOX}?page=1");
        for (limit, succeeds) in [(2, false), (3, true)] {
            let mut transport = FakeTransport::new(json!({
                "type":"OrderedCollection", "orderedItems":[old.clone(), old.clone()],
                "next":page_url
            }));
            transport.docs.insert(
                page_url.clone(),
                json!({"type":"OrderedCollectionPage", "orderedItems":[note()]}),
            );
            let client = FederationClient::new(transport)
                .with_recent_item_limit(std::num::NonZeroU8::new(limit).unwrap());
            let result = client
                .verify_public_post_at(&actor(), CODE, issued(), now())
                .await;
            if succeeds {
                assert!(result.is_ok());
            } else {
                assert_eq!(result.err(), Some(FederationError::ScanLimitReached));
            }
            let calls = client.transport.calls.lock().unwrap();
            assert_eq!(calls.len(), if succeeds { 4 } else { 3 });
            assert_eq!(calls.iter().any(|(url, _)| url == &page_url), succeeds);
        }
    }

    #[tokio::test]
    async fn reaching_the_window_does_not_hide_a_page_cycle() {
        let mut old = note();
        old["published"] = json!("2025-01-01T00:00:00Z");
        let transport = FakeTransport::new(json!({
            "type":"OrderedCollection", "orderedItems":vec![old; 10], "next":OUTBOX
        }));
        let client = FederationClient::new(transport);
        assert_eq!(
            client
                .verify_public_post_at(&actor(), CODE, issued(), now())
                .await
                .err(),
            Some(FederationError::PageCycle)
        );
        assert_eq!(client.transport.calls.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn tenth_recent_item_can_follow_both_create_and_note_references() {
        let mut transport = FakeTransport::new(json!({"type":"OrderedCollection"}));
        let mut items = Vec::new();
        for n in 1..=11 {
            let create_id = format!("https://social.example.com/activities/{n}");
            let note_id = format!("https://social.example.com/notes/{n}");
            items.push(json!(create_id));
            transport.docs.insert(
                create_id.clone(),
                json!({"id":create_id, "type":"Create", "actor":ACTOR, "object":note_id}),
            );
            let mut current = note();
            current["id"] = json!(note_id);
            if n < 10 {
                current["published"] = json!("2025-01-01T00:00:00Z");
            }
            transport.docs.insert(note_id, current);
        }
        transport.docs.insert(
            OUTBOX.into(),
            json!({"type":"OrderedCollection", "orderedItems":items}),
        );
        let client = FederationClient::new(transport);
        let proof = client
            .verify_public_post_at(&actor(), CODE, issued(), now())
            .await
            .unwrap();
        assert_eq!(proof.post_id(), "https://social.example.com/notes/10");
        let calls = client.transport.calls.lock().unwrap();
        assert_eq!(calls.len(), 23); // WebFinger, actor, outbox, and 20 references
        assert!(!calls.iter().any(|(url, _)| url.ends_with("/11")));
    }

    #[tokio::test]
    async fn provider_failure_is_explicit_and_not_rest_fallback_or_success() {
        struct Denied;
        impl FederationTransport for Denied {
            fn get_ap_document<'a>(&'a self, _: &'a Url, _: bool, _: usize) -> DocumentFuture<'a> {
                Box::pin(async { Err(FederationError::HttpStatus(403)) })
            }
            fn get_json<'a>(&'a self, _: &'a Url, _: bool) -> JsonFuture<'a> {
                Box::pin(async { Err(FederationError::HttpStatus(403)) })
            }
        }
        assert!(matches!(
            FederationClient::new(Denied)
                .resolve_account("alice@social.example.com")
                .await,
            Err(FederationError::HttpStatus(403))
        ));
    }

    #[tokio::test]
    async fn empty_collection_items_do_not_hide_the_first_page() {
        let page_url = format!("{OUTBOX}?page=1");
        let mut transport = FakeTransport::new(
            json!({"type":"OrderedCollection", "orderedItems":[], "first":page_url}),
        );
        transport.docs.insert(
            page_url,
            json!({"type":"OrderedCollectionPage", "orderedItems":[note()]}),
        );
        assert!(FederationClient::new(transport)
            .verify_public_post_at(&actor(), CODE, issued(), now())
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn rejects_http_page_links_without_downgrade_rewrite_or_native_retry() {
        for key in ["first", "next"] {
            let mut page = json!({"type":"OrderedCollection","orderedItems":[]});
            page[key] = json!("http://social.example.com/users/alice/outbox?cursor=0");
            let client = FederationClient::new(FakeTransport::new(page));
            assert_eq!(
                client
                    .verify_public_post_at(&actor(), CODE, issued(), now())
                    .await
                    .err(),
                Some(FederationError::UnsafeUrl)
            );
            let calls = client.transport.calls.lock().unwrap();
            assert_eq!(calls.len(), 3);
            assert_eq!(calls.last().unwrap().0, OUTBOX);
        }
    }

    #[tokio::test]
    async fn repeated_first_page_stops_before_a_second_get_or_native_fallback() {
        let first = format!("{OUTBOX}?page=true");
        let envelope = json!({"id":OUTBOX,"type":"OrderedCollection","first":first});
        let mut transport = FakeTransport::new(envelope.clone());
        transport.docs.insert(first.clone(), envelope);
        let client = FederationClient::new(transport);
        assert_eq!(
            client
                .verify_public_post_at(&actor(), CODE, issued(), now())
                .await
                .err(),
            Some(FederationError::PageCycle)
        );
        let calls = client.transport.calls.lock().unwrap();
        let addresses: Vec<_> = calls.iter().map(|(url, _)| url.as_str()).collect();
        let account = AccountHandle::parse("alice@social.example.com").unwrap();
        assert_eq!(
            addresses,
            [account.lookup_url().as_str(), ACTOR, OUTBOX, &first]
        );
    }

    #[tokio::test]
    async fn page_bound_is_checked_before_fetching_an_extra_page() {
        let mut transport = FakeTransport::new(
            json!({"type":"OrderedCollection", "first":format!("{OUTBOX}?page=1")}),
        );
        for page in 1..=MAX_PAGES {
            transport.docs.insert(format!("{OUTBOX}?page={page}"), json!({"type":"OrderedCollectionPage", "orderedItems":[], "next":format!("{OUTBOX}?page={}", page+1)}));
        }
        let client = FederationClient::new(transport);
        assert!(matches!(
            client
                .verify_public_post_at(&actor(), CODE, issued(), now())
                .await,
            Err(FederationError::ScanLimitReached)
        ));
        let calls = client.transport.calls.lock().unwrap();
        assert_eq!(
            calls
                .iter()
                .filter(|(url, _)| url.starts_with(OUTBOX))
                .count(),
            MAX_PAGES
        );
        assert!(!calls
            .iter()
            .any(|(url, _)| url == &format!("{OUTBOX}?page={MAX_PAGES}")));
    }

    #[tokio::test]
    async fn account_domain_may_differ_from_authoritative_actor_server() {
        let alias = AccountHandle::parse("alice@accounts.example.com").unwrap();
        let mut transport =
            FakeTransport::new(json!({"type":"OrderedCollection", "orderedItems":[note()]}));
        transport.docs.insert(alias.lookup_url().to_string(), json!({"subject":alias.resource(), "links":[{"rel":"self","type":"application/activity+json","href":ACTOR}]}));
        let client = FederationClient::new(transport);
        let resolved = client
            .resolve_account("alice@accounts.example.com")
            .await
            .unwrap();
        assert_eq!(resolved.id, ACTOR);
        assert_eq!(resolved.handle, "@alice@accounts.example.com");
        assert!(client
            .verify_public_post_at(&resolved, CODE, issued(), now())
            .await
            .is_ok());
    }
}
