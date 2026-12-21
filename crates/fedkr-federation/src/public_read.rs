//! Opt-in diagnostic for one public account, never part of offline CI.
//! Use the real transport's public GET path; signing, POSTs and user data
//! output are deliberately unavailable to this test.
use super::*;
use crate::{
    http_signature::RequestSigner,
    nodeinfo::{self, LinkPolicy},
    transport::{DocumentFuture, HttpTransport, JsonFuture},
    webfinger,
};
use std::sync::Arc;

// The opt-in diagnostic samples one explicitly chosen item. Its position is
// independent of the login search window.
const MAX_DIAGNOSTIC_ITEM_POSITION: usize = 30;

struct NoKey;
impl RequestSigner for NoKey {
    fn sign_get(
        &self,
        _: &Url,
        _: DateTime<Utc>,
    ) -> Result<Vec<(String, String)>, FederationError> {
        Err(FederationError::InvalidSigningKey)
    }
}

struct PublicGet(HttpTransport);
impl FederationTransport for PublicGet {
    fn get_json<'a>(&'a self, url: &'a Url, _: bool) -> JsonFuture<'a> {
        self.0.get_json(url, false)
    }

    fn get_ap_document<'a>(&'a self, url: &'a Url, _: bool, limit: usize) -> DocumentFuture<'a> {
        self.0.get_ap_document(url, false, limit)
    }
}

async fn metadata(http: &PublicGet, base: &Url) -> Result<(), FederationError> {
    let discovery = nodeinfo::discovery_url(base).map_err(|_| FederationError::UnsafeUrl)?;
    let data = http.get_json(&discovery, false).await?;
    let link = match nodeinfo::select_link(&data, LinkPolicy::SameOrigin(base)) {
        Ok(link) => link,
        Err(reason) => {
            println!("nodeinfo={reason:?}");
            return Ok(());
        }
    };
    let data = http.get_json(&link.url, false).await?;
    let info = nodeinfo::Document::parse(&data).map_err(|_| FederationError::InvalidJson)?;
    let name = info
        .software
        .name
        .as_deref()
        .filter(|s| {
            s.len() <= 48
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
        })
        .unwrap_or("unknown");
    println!("nodeinfo={} software={name}", info.schema_version.as_str());
    Ok(())
}

async fn inspect(account: &AccountHandle, sample: Option<usize>) -> Result<(), FederationError> {
    let http = PublicGet(HttpTransport::new(Arc::new(NoKey)));
    if let Err(err) = metadata(&http, &account.lookup_url()).await {
        println!("nodeinfo={err:?}");
    }
    let actor_url = webfinger::lookup(&http, account).await?;
    println!("webfinger=ok");
    let mut budget = FetchBudget::new(std::num::NonZeroU8::MIN);
    let actor = fetch_actor(&http, &mut budget, account, &actor_url).await?;
    println!("actor=ok");
    let outbox = same_origin_url(&actor.outbox, &actor_url)?;
    let mut page = read_document(&http, &mut budget, &outbox).await?;
    if !is_collection(&page) {
        return Err(FederationError::InvalidOutbox);
    }
    println!("outbox=ok");
    if collection_items(&page).is_none_or(|items| items.is_empty()) {
        if let Some(first) = next_page(&page) {
            if link_id(first).is_some_and(|href| href.to_ascii_lowercase().starts_with("http:")) {
                println!("page_link=http");
            }
            let mut seen = HashSet::from([outbox.to_string()]);
            page = follow_page(&http, &mut budget, &actor_url, &mut seen, first).await?;
            if !is_collection(&page) {
                return Err(FederationError::InvalidOutbox);
            }
            // Report a repeated first link like the verifier, without
            // fetching a continuation page in this one-page diagnostic.
            if collection_items(&page).is_none_or(|items| items.is_empty()) {
                if let Some(target) = next_page(&page) {
                    page_target(&actor_url, &seen, target)?;
                }
            }
        }
    }
    let items = collection_items(&page).ok_or(FederationError::InvalidOutbox)?;
    let links = items
        .iter()
        .filter(|item| item.is_string() || item["type"] == "Link")
        .count();
    let mut notes = 0;
    let mut public = 0;
    for item in items {
        let note = if item["type"] == "Create" {
            &item["object"]
        } else {
            item
        };
        if note["type"] == "Note" && exact_actor(&note["attributedTo"], &actor.id) {
            notes += 1;
            public += usize::from(ap_core::is_public(note));
        }
    }
    println!(
        "page=ok items={} links={links} inline_own_notes={notes} inline_public_notes={public} next={}",
        items.len(),
        !page["next"].is_null()
    );
    // Only sample an explicitly selected item. Never crawl the whole list
    // or follow an Announce. Use the same ID and origin checks as login.
    if let Some(position) = sample {
        let item = items
            .get(position - 1)
            .ok_or(FederationError::InvalidOutbox)?;
        let mut reads = 0;
        let entry = dereference(&http, &mut budget, item, &actor_url, &mut reads).await?;
        let note = match entry["type"].as_str() {
            Some("Create") if exact_actor(&entry["actor"], &actor.id) => {
                println!("sample={position} create_author=ok");
                dereference(&http, &mut budget, &entry["object"], &actor_url, &mut reads).await?
            }
            Some("Note") => entry,
            Some("Create") => return Err(FederationError::InvalidActor),
            _ => {
                println!("sample={position} not_a_note=true references={reads}");
                return Ok(());
            }
        };
        if note["type"] != "Note" || !exact_actor(&note["attributedTo"], &actor.id) {
            return Err(FederationError::InvalidOutbox);
        }
        same_origin_url(
            note["id"].as_str().ok_or(FederationError::InvalidOutbox)?,
            &actor_url,
        )?;
        println!(
            "sample={position} note_author=ok public={} published={} content={} references={reads}",
            ap_core::is_public(&note),
            parse_date(&note["published"]).is_some(),
            note["content"].is_string()
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore = "public HTTPS GETs: set FEDKR_PUBLIC_ACCOUNT to one public user@server"]
async fn public_read_smoke() {
    let input = std::env::var("FEDKR_PUBLIC_ACCOUNT").expect("set FEDKR_PUBLIC_ACCOUNT");
    let account = AccountHandle::parse(&input).expect("invalid public account");
    let sample = std::env::var_os("FEDKR_PUBLIC_ITEM").map(|value| {
        value
            .to_str()
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|n| (1..=MAX_DIAGNOSTIC_ITEM_POSITION).contains(n))
            .expect("FEDKR_PUBLIC_ITEM must be 1..=30")
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(45),
        inspect(&account, sample),
    )
    .await
    .expect("public read timed out")
    .expect("public read failed");
}
