//! Administrator-triggered public instance metadata. No profiles or content.
use super::*;
use crate::moderation::workers::{PeerEvidence, PeerReview};

use std::{
    collections::{BTreeSet, HashMap},
    sync::LazyLock,
};
use tokio::sync::Mutex;

const SOURCE: &str = "https://ap.fediverse.kr/api/v1/instance/peers";
const DAY: Duration = Duration::from_secs(86400);
const INTERVAL: Duration = Duration::from_secs(900);

pub(crate) fn normalize(input: &str) -> Option<String> {
    let host = input.trim().strip_suffix('.').unwrap_or(input.trim());
    if host.len() > 1024
        || host.contains(['\\', '%'])
        || host.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    let name = canonical_domain(host).ok()?;
    (name.contains('.')
        && name.len() <= 253
        && !matches!(name.as_str(), "ap.fediverse.kr" | "fediverse.kr")
        && name.split('.').all(|part| {
            !part.is_empty()
                && part.len() <= 63
                && !part.starts_with('-')
                && !part.ends_with('-')
                && part.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        }))
    .then_some(name)
}

fn evidence(domain: &str, info: &NodeInfo) -> Option<PeerEvidence> {
    for (field, text) in [("서버 이름", &info.name), ("서버 설명", &info.description)] {
        let Some(text) = text else { continue };
        let plain = crate::directory::rich_text::render_description(text).plain;
        let text = plain.split_whitespace().collect::<Vec<_>>().join(" ");
        if let Some(i) = text.chars().position(
            |c| matches!(c,'\u{ac00}'..='\u{d7a3}'|'\u{1100}'..='\u{11ff}'|'\u{3131}'..='\u{318e}'),
        ) {
            let start = i.saturating_sub(40);
            let mut excerpt: String = text.chars().skip(start).take(116).collect();
            if start != 0 {
                excerpt.insert(0, '…');
            }
            if text.chars().count() > start + 116 {
                excerpt.push('…');
            }
            return Some(PeerEvidence {
                domain: domain.into(),
                field: field.into(),
                excerpt,
                checked_at: Utc::now().to_rfc3339(),
            });
        }
    }
    None
}

// No redirects, credentials, homepage or arbitrary target supplied by a client.
// Apply the directory transport's pinned DNS/address and body checks to each GET.
struct PeerHttp<'a>(&'a str);
impl SiteTransport for PeerHttp<'_> {
    fn get<'a>(&'a self, url: &'a Url, cap: usize) -> FetchFuture<'a> {
        Box::pin(async move {
            if url.scheme() != "https"
                || url.port().is_some()
                || url.domain() != Some(self.0)
                || url.path() == "/"
                || url.query().is_some()
            {
                return Err("invalid_peer");
            }
            fetch_limited(url, cap, true, 0).await.map(|x| x.0)
        })
    }
}

async fn source() -> Result<BTreeSet<String>, &'static str> {
    let url = safe_url(SOURCE).map_err(|_| "invalid_source")?;
    let reply = PeerHttp("ap.fediverse.kr").get(&url, PAGE_LIMIT).await?;
    if reply.status != 200 {
        return Err("peers_unavailable");
    }
    let names: Vec<String> = serde_json::from_slice(&reply.body?).map_err(|_| "invalid_peers")?;
    let peers: BTreeSet<_> = names.iter().filter_map(|s| normalize(s)).collect();
    if !names.is_empty() && peers.is_empty() {
        return Err("invalid_peers");
    }
    Ok(peers)
}

#[derive(Default)]
struct Cache {
    checked: Option<Instant>,
    source_at: Option<String>,
    fetched: Option<Instant>,
    failed: bool,
    names: BTreeSet<String>,
    samples: HashMap<String, (Instant, Result<Option<PeerEvidence>, ()>)>,
}
static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(|| Mutex::new(Cache::default()));
impl Cache {
    fn cooling(&self) -> bool {
        self.checked.is_some_and(|t| t.elapsed() < INTERVAL)
    }
    fn prune(&mut self, registered: &HashSet<String>) {
        if self.fetched.is_some_and(|t| t.elapsed() >= DAY) {
            self.names.clear();
            self.source_at = None;
        }
        self.samples.retain(|name, (t, _)| {
            t.elapsed() < DAY && self.names.contains(name) && !registered.contains(name)
        });
    }
    fn view(&self, registered: &HashSet<String>) -> PeerReview {
        let mut view = PeerReview {
            source_at: self.source_at.clone(),
            failed: self.failed,
            cooling: self.cooling(),
            ..Default::default()
        };
        for domain in self.names.iter().filter(|d| !registered.contains(*d)) {
            match self.samples.get(domain) {
                Some((_, Ok(hit))) => {
                    view.checked += 1;
                    if let Some(hit) = hit {
                        view.matches.push(hit.clone());
                    }
                }
                Some((_, Err(()))) => view.unavailable += 1,
                None => view.remaining += 1,
            }
        }
        view
    }
    async fn check_next(&mut self, registered: &HashSet<String>) {
        if self.cooling() {
            return;
        }
        self.checked = Some(Instant::now());
        if self
            .fetched
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(3600))
        {
            self.failed = true;
            let Ok(names) = source().await else { return };
            self.names = names;
            self.fetched = Some(Instant::now());
            self.source_at = Some(Utc::now().to_rfc3339());
            self.failed = false;
            self.prune(registered);
        }
        let Some(domain) = self
            .names
            .iter()
            .find(|name| !registered.contains(*name) && !self.samples.contains_key(*name))
            .cloned()
        else {
            return;
        };
        let Ok(base) = safe_url(&format!("https://{domain}/")) else {
            return;
        };
        let result = nodeinfo_probe(&PeerHttp(&domain), &base)
            .await
            .ok()
            .and_then(|o| o.nodeinfo)
            .ok_or(())
            .map(|info| evidence(&domain, &info));
        self.samples.insert(domain, (Instant::now(), result));
    }
}

pub async fn review(
    db: &crate::backend::db::Database,
    session: &crate::backend::auth::AuthenticatedSession,
    refresh: bool,
) -> Result<PeerReview, crate::backend::moderation::Error> {
    use crate::backend::moderation::Error;
    let registered = db.directory_exclusions(session).await?;
    let mut cache = CACHE.try_lock().map_err(|_| Error::RefreshTooSoon)?;
    cache.prune(&registered);
    if !refresh {
        return Ok(cache.view(&registered));
    }
    if tokio::time::timeout(Duration::from_secs(15), cache.check_next(&registered))
        .await
        .is_err()
    {
        cache.failed = true;
        cache.fetched = None;
    }
    // Never keep database locks over the network, and recheck both authorization
    // and registration before releasing cached evidence to this session.
    let registered = db.directory_exclusions(session).await?;
    cache.prune(&registered);
    Ok(cache.view(&registered))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn peer_evidence_only_uses_public_plain_text_and_excludes_registered_names() {
        let info=parse_nodeinfo(&serde_json::json!({"version":"2.0","metadata":{"nodeDescription":"<p>한국어 모임</p>","maintainer":{"name":"개인 정보"}}})).unwrap();
        let domain = "test.example.org";
        let hit = evidence(domain, &info).unwrap();
        assert_eq!(hit.excerpt, "한국어 모임");
        let other=parse_nodeinfo(&serde_json::json!({"version":"2.1","metadata":{"nodeName":"example","maintainer":{"name":"개인 정보"}}})).unwrap();
        assert!(evidence(domain, &other).is_none());
        let mut cache = Cache::default();
        cache.names.extend(
            [domain, "Test.Example.org."]
                .iter()
                .filter_map(|s| normalize(s)),
        );
        cache
            .samples
            .insert(domain.into(), (Instant::now(), Ok(Some(hit))));
        assert_eq!(cache.view(&HashSet::new()).matches.len(), 1);
        assert!(cache
            .view(&HashSet::from([domain.to_string()]))
            .matches
            .is_empty());
        cache.checked = Some(Instant::now());
        assert!(cache.cooling());
        cache.prune(&HashSet::from([domain.to_string()]));
        assert!(cache.samples.is_empty());
    }
    #[test]
    fn peer_names_are_canonical_and_never_paths_or_ips() {
        assert_eq!(normalize("EXAMPLE.ORG.").as_deref(), Some("example.org"));
        for invalid in [
            "localhost",
            "127.0.0.1",
            "a.com/path",
            "a.com:8080",
            "user@a.org",
            "evil.org\\x",
            "fake example.org",
            "ap.fediverse.kr",
        ] {
            assert!(normalize(invalid).is_none(), "{invalid}");
        }
    }
}
