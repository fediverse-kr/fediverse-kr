//! Bounded unsigned public-site reads. Authentication remains AP-only and signed.
use super::{
    directory::{canonical_domain, CrawlJob, Icon, NodeInfo, Observation, SiteImages},
    federation::{
        nodeinfo,
        transport::{pinned_request, safe_url},
        FederationError,
    },
};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::{
    collections::HashSet,
    future::Future,
    pin::Pin,
    time::{Duration, Instant},
};
use url::Url;

mod description_api;
mod details;
pub(crate) use details::refresh as refresh_details;
pub mod peers;
pub const PAGE_LIMIT: usize = 256 * 1024;
pub const ICON_LIMIT: usize = 512 * 1024;
pub type FetchFuture<'a, T = Reply> =
    Pin<Box<dyn Future<Output = Result<T, &'static str>> + Send + 'a>>;
#[derive(Clone, Debug)]
pub struct Reply {
    pub url: Url,
    pub status: u16,
    pub body: Result<Vec<u8>, &'static str>,
}
pub trait SiteTransport: Send + Sync {
    fn get<'a>(&'a self, url: &'a Url, max_bytes: usize) -> FetchFuture<'a>;

    fn description_api<'a>(
        &'a self,
        _domain: &'a str,
        _software: &'a str,
    ) -> FetchFuture<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }

    fn probe<'a>(&'a self, url: &'a Url) -> FetchFuture<'a, (Reply, DateTime<Utc>)> {
        Box::pin(async move {
            self.get(url, PAGE_LIMIT)
                .await
                .map(|reply| (reply, Utc::now()))
        })
    }
}
pub struct PublicHttp;
impl SiteTransport for PublicHttp {
    fn description_api<'a>(
        &'a self,
        domain: &'a str,
        software: &'a str,
    ) -> FetchFuture<'a, Option<String>> {
        Box::pin(description_api::fetch(domain, software))
    }

    fn get<'a>(&'a self, input: &'a Url, cap: usize) -> FetchFuture<'a> {
        Box::pin(async move { fetch(input, cap, false).await.map(|(reply, _)| reply) })
    }

    fn probe<'a>(&'a self, input: &'a Url) -> FetchFuture<'a, (Reply, DateTime<Utc>)> {
        Box::pin(fetch(input, PAGE_LIMIT, true))
    }
}

async fn fetch(
    input: &Url,
    cap: usize,
    nodeinfo: bool,
) -> Result<(Reply, DateTime<Utc>), &'static str> {
    fetch_limited(input, cap, nodeinfo, 3).await
}

async fn fetch_limited(
    input: &Url,
    cap: usize,
    nodeinfo: bool,
    max_redirects: usize,
) -> Result<(Reply, DateTime<Utc>), &'static str> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    tokio::time::timeout_at(deadline, async {
        let mut url = safe_url(input.as_str()).map_err(|_| "unsafe_url")?;
        for redirect in 0..=max_redirects {
            if nodeinfo && url.path() == "/" {
                return Err("invalid_nodeinfo_link");
            }
            let request =
                pinned_request(reqwest::Method::GET, &url)
                    .await
                    .map_err(|e| match e {
                        FederationError::UnsafeUrl | FederationError::UnsafeAddress => {
                            "unsafe_host"
                        }
                        _ => "unreachable_host",
                    })?;
            let mut response = request
                .header("user-agent", "fediverse.kr/2 site-directory")
                .header(
                    "accept",
                    if nodeinfo {
                        "application/json, application/jrd+json, */*;q=0.1"
                    } else {
                        "application/json, text/html, image/*;q=0.8"
                    },
                )
                .send()
                .await
                .map_err(|_| "network_error")?;
            let status = response.status().as_u16();
            if [301, 302, 303, 307, 308].contains(&status) {
                if redirect == max_redirects {
                    return Err("redirect_limit");
                }
                let location = response
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .ok_or("invalid_redirect")?;
                url = safe_url(url.join(location).map_err(|_| "invalid_redirect")?.as_str())
                    .map_err(|_| "unsafe_redirect")?;
                continue;
            }
            let checked_at = Utc::now();
            if status == 429 || (status == 503 && response.headers().contains_key("retry-after")) {
                return Err("upstream_backoff");
            }
            let body = if status != 200 {
                Ok(Vec::new())
            } else {
                tokio::time::timeout_at(deadline, read_body(&mut response, cap))
                    .await
                    .unwrap_or(Err("body_read_timeout"))
            };
            return Ok((Reply { url, status, body }, checked_at));
        }
        Err("redirect_limit")
    })
    .await
    .map_err(|_| "request_timeout")?
}

async fn read_body(response: &mut reqwest::Response, cap: usize) -> Result<Vec<u8>, &'static str> {
    if response.content_length().is_some_and(|n| n > cap as u64) {
        return Err("body_too_large");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "body_read_error")? {
        if bytes.len().saturating_add(chunk.len()) > cap {
            return Err("body_too_large");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}
fn parse_nodeinfo(v: &Value) -> Result<NodeInfo, &'static str> {
    let document = nodeinfo::Document::parse(v).map_err(|_| "unsupported_nodeinfo")?;
    let count = |value: Option<u64>| value.and_then(|v| i64::try_from(v).ok());
    Ok(NodeInfo {
        name: document.metadata_text("nodeName", 1024),
        // FEP-0151: the NodeInfo document is already bounded by PAGE_LIMIT.
        description: v["metadata"]["nodeDescription"]
            .as_str()
            .and_then(details::description),
        description_checked: false,
        software: document.software.name,
        version: document.software.version,
        registration_open: document.open_registrations,
        users: count(document.usage.users.total),
        active_users: count(document.usage.users.active_month),
        posts: count(document.usage.local_posts),
    })
}
const MANIFEST_LIMIT: usize = 64 * 1024;
const ICON_CANDIDATE_LIMIT: usize = 8;
const SITE_IMAGE_CANDIDATE_LIMIT: usize = 4;
const ICON_FETCH_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CandidateKind {
    Icon,
    SiteImage,
}

#[derive(Clone, Debug)]
struct IconCandidate {
    url: Url,
    declared_area: u64,
    source_priority: u8,
    kind: CandidateKind,
}

#[derive(Default)]
struct IconLinks {
    description: Option<String>,
    icons: Vec<IconCandidate>,
    site_images: Vec<IconCandidate>,
    manifests: Vec<Url>,
}

fn safe_link(base: &Url, href: &str) -> Option<Url> {
    base.join(href)
        .ok()
        .filter(|url| url.path() != "/" || url.origin() != base.origin())
        .and_then(|url| safe_url(url.as_str()).ok())
}

fn declared_icon_area(value: Option<&str>) -> u64 {
    value
        .into_iter()
        .flat_map(str::split_ascii_whitespace)
        .filter_map(|size| {
            if size.eq_ignore_ascii_case("any") {
                return Some(u64::MAX / 2);
            }
            let (width, height) = size.split_once('x')?;
            let width = width.parse::<u64>().ok()?;
            let height = height.parse::<u64>().ok()?;
            width.checked_mul(height)
        })
        .max()
        .unwrap_or_default()
}

fn push_icon_candidate(links: &mut IconLinks, url: Url, declared_area: u64, source_priority: u8) {
    if !links.icons.iter().any(|candidate| candidate.url == url) {
        links.icons.push(IconCandidate {
            url,
            declared_area,
            source_priority,
            kind: CandidateKind::Icon,
        });
    }
}

fn push_site_image_candidate(links: &mut IconLinks, url: Url, source_priority: u8) {
    if !links
        .site_images
        .iter()
        .any(|candidate| candidate.url == url)
    {
        links.site_images.push(IconCandidate {
            url,
            declared_area: 0,
            source_priority,
            kind: CandidateKind::SiteImage,
        });
    }
}

fn icon_links(html: &[u8], base: &Url) -> IconLinks {
    use html2text::Element;

    // Parse once: a string containing "<meta>" in a script or comment
    // is not a tag, and the body is not a source of server summaries.
    let mut links = IconLinks::default();
    let Ok(dom) = html2text::config::plain_no_decorate().parse_html(html) else {
        return links;
    };
    let mut todo = vec![(dom.document.clone(), false)];
    let mut standard_description = None;
    while let Some((node, in_head)) = todo.pop() {
        let mut in_head = in_head;
        if let Element { name, attrs, .. } = &node.data {
            match name.local.as_ref() {
                "head" => in_head = true,
                "body" => in_head = false,
                "template" | "noscript" | "svg" | "math" => continue,
                _ => {}
            }
            let attrs = attrs.borrow();
            let attr = |key: &str| {
                attrs
                    .iter()
                    .find(|a| a.name.local.as_ref() == key)
                    .map(|a| a.value.as_ref())
            };
            match name.local.as_ref() {
                "meta" => {
                    let Some(key) = attr("property").or_else(|| attr("name")) else {
                        continue;
                    };
                    let Some(content) = attr("content") else {
                        continue;
                    };
                    let key = key.trim().to_ascii_lowercase();
                    match key.as_str() {
                        "og:description" | "description" if in_head => {
                            let slot = if key == "og:description" {
                                &mut links.description
                            } else {
                                &mut standard_description
                            };
                            if slot.is_none() {
                                *slot = details::description(content).filter(|s| !s.is_empty());
                            }
                        }
                        "og:image"
                        | "og:image:url"
                        | "og:image:secure_url"
                        | "twitter:image"
                        | "twitter:image:src" => {
                            if let Some(url) = safe_link(base, content) {
                                push_site_image_candidate(
                                    &mut links,
                                    url,
                                    u8::from(key.starts_with("og:")) + 1,
                                );
                            }
                        }
                        _ => {}
                    }
                }
                "link" => {
                    let Some(rel) = attr("rel") else { continue };
                    let Some(url) = attr("href").and_then(|s| safe_link(base, s)) else {
                        continue;
                    };
                    let has = |kind: &str| {
                        rel.split_ascii_whitespace()
                            .any(|v| v.eq_ignore_ascii_case(kind))
                    };
                    if has("manifest") && !links.manifests.contains(&url) {
                        links.manifests.push(url.clone());
                    }
                    let icon = has("icon");
                    let apple = has("apple-touch-icon") || has("apple-touch-icon-precomposed");
                    if icon || apple {
                        push_icon_candidate(
                            &mut links,
                            url,
                            declared_icon_area(attr("sizes")),
                            u8::from(icon) + u8::from(apple),
                        );
                    }
                }
                _ => {}
            }
        }
        todo.extend(
            node.children
                .borrow()
                .iter()
                .rev()
                .map(|child| (child.clone(), in_head)),
        );
    }
    links.description = links.description.or(standard_description);
    links
}

fn manifest_icon_candidates(bytes: &[u8], base: &Url) -> Vec<IconCandidate> {
    serde_json::from_slice::<Value>(bytes)
        .ok()
        .and_then(|manifest| manifest.get("icons")?.as_array().cloned())
        .into_iter()
        .flatten()
        .filter_map(|icon| {
            let url = safe_link(base, icon.get("src")?.as_str()?)?;
            Some(IconCandidate {
                url,
                declared_area: declared_icon_area(icon.get("sizes").and_then(Value::as_str)),
                source_priority: 0,
                kind: CandidateKind::Icon,
            })
        })
        .collect()
}

async fn icon_reply<T: SiteTransport>(transport: &T, url: &Url, limit: usize) -> Option<Reply> {
    tokio::time::timeout(ICON_FETCH_TIMEOUT, transport.get(url, limit))
        .await
        .ok()?
        .ok()
}

async fn best_icon<T: SiteTransport>(
    transport: &T,
    mut candidates: Vec<IconCandidate>,
    mut site_images: Vec<IconCandidate>,
    fallback: Url,
) -> (Option<Icon>, Option<Icon>) {
    // The conventional fallback must remain reachable even if a malicious or
    // noisy page advertises more ranked candidates than the request budget.
    candidates.retain(|candidate| candidate.url != fallback);
    candidates.sort_by(|left, right| {
        right
            .declared_area
            .cmp(&left.declared_area)
            .then_with(|| right.source_priority.cmp(&left.source_priority))
    });
    site_images.sort_by(|left, right| {
        right
            .source_priority
            .cmp(&left.source_priority)
            .then_with(|| right.declared_area.cmp(&left.declared_area))
    });
    candidates.retain(|candidate| candidate.url != fallback);
    site_images.retain(|candidate| candidate.url != fallback);
    let mut selected = Vec::new();
    let mut seen = HashSet::new();
    for candidate in site_images.iter().take(SITE_IMAGE_CANDIDATE_LIMIT).chain(
        candidates
            .iter()
            .take(ICON_CANDIDATE_LIMIT - SITE_IMAGE_CANDIDATE_LIMIT),
    ) {
        if seen.insert(candidate.url.clone()) {
            selected.push(candidate.clone());
        }
    }
    for candidate in site_images.iter().chain(candidates.iter()) {
        if selected.len() >= ICON_CANDIDATE_LIMIT {
            break;
        }
        if seen.insert(candidate.url.clone()) {
            selected.push(candidate.clone());
        }
    }
    let mut best_icon: Option<((u8, u64), Icon)> = None;
    let mut best_header: Option<(u64, Icon)> = None;
    let fallback = IconCandidate {
        url: fallback,
        declared_area: 0,
        source_priority: 0,
        kind: CandidateKind::Icon,
    };
    for candidate in selected.into_iter().chain(std::iter::once(fallback)) {
        let Some(Reply {
            status: 200,
            body: Ok(bytes),
            ..
        }) = icon_reply(transport, &candidate.url, ICON_LIMIT).await
        else {
            continue;
        };
        if bytes.is_empty() || bytes.len() > ICON_LIMIT {
            continue;
        }
        let Some(mime) = crate::backend::media::image_mime(&bytes) else {
            continue;
        };
        // One URL can be advertised for both roles. Fetch once, preserve the
        // declarations, and select each role independently.
        let is_icon = candidate.kind == CandidateKind::Icon
            || candidates.iter().any(|item| item.url == candidate.url);
        let is_header = candidate.kind == CandidateKind::SiteImage
            || site_images.iter().any(|item| item.url == candidate.url);
        if is_header && mime != "image/svg+xml" {
            if let Some((width, height)) =
                crate::backend::media::validation::decoded_raster_dimensions(&bytes)
            {
                let area = u64::from(width) * u64::from(height);
                if site_image_dimensions_suitable(width, height)
                    && best_header.as_ref().is_none_or(|(old, _)| area > *old)
                {
                    best_header = Some((
                        area,
                        Icon {
                            mime,
                            bytes: bytes.clone(),
                        },
                    ));
                }
            }
        }
        if is_icon {
            let score = if mime == "image/svg+xml" {
                (2, u64::MAX)
            } else {
                let Some(area) = crate::backend::media::validation::decoded_raster_area(&bytes)
                else {
                    continue;
                };
                (1, area)
            };
            if best_icon.as_ref().is_none_or(|(old, _)| score > *old) {
                best_icon = Some((score, Icon { mime, bytes }));
            }
        }
    }
    let icon = best_icon.map(|(_, icon)| icon);
    let header = best_header
        .map(|(_, image)| image)
        .filter(|image| icon.as_ref().is_none_or(|icon| icon.bytes != image.bytes));
    (icon, header)
}

pub(crate) fn site_image_dimensions_suitable(width: u32, height: u32) -> bool {
    const MIN_EDGE: u32 = 160;
    const MIN_AREA: u64 = 40_000;
    if width < MIN_EDGE || height < MIN_EDGE {
        return false;
    }
    let (width, height) = (u64::from(width), u64::from(height));
    let Some(area) = width.checked_mul(height) else {
        return false;
    };
    area >= MIN_AREA && width * 5 >= height * 4 && width * 5 <= height * 12
}
pub(crate) fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    use image::ImageFormat;
    // Imported bytes are kept intact, not transcoded. Signature recognition is
    // independent of enabled decoders and does not validate a complete image.
    // Keep an explicit raster allowlist rather than trusting remote MIME types
    // or silently serving every format the library may learn in the future.
    let format = image::guess_format(bytes).ok()?;
    match format {
        ImageFormat::Png
        | ImageFormat::Jpeg
        | ImageFormat::Gif
        | ImageFormat::WebP
        | ImageFormat::Ico
        | ImageFormat::Avif
        | ImageFormat::Bmp
        | ImageFormat::Tiff => Some(format.to_mime_type()),
        _ => None, // SVG requires the separate bounded XML + sandbox path.
    }
}
const RECHECKS: usize = 2;
const RECHECK_DELAY: Duration = Duration::from_secs(2);

// A missing, blocked or malformed NodeInfo document is not an outage. Only
// network failures and server errors participate in outage confirmation.
async fn nodeinfo_probe<T: SiteTransport>(
    transport: &T,
    base: &Url,
) -> Result<Observation, &'static str> {
    let start = Instant::now();
    let mut url = nodeinfo::discovery_url(base).map_err(|_| "probe_policy")?;
    for discovery in [true, false] {
        let (reply, checked_at) = match transport.probe(&url).await {
            Ok(answer) => answer,
            Err(e @ ("network_error" | "unreachable_host" | "request_timeout")) => {
                return Ok(Observation::failed(&format!("nodeinfo_{e}")))
            }
            Err("upstream_backoff") => return Err("upstream_backoff"),
            Err("unsafe_url" | "unsafe_host" | "unsafe_redirect") => return Err("probe_policy"),
            Err(_) => return Err("nodeinfo_unavailable"),
        };
        let status = reply.status;
        let info = match status {
            429 => return Err("upstream_backoff"),
            501 => return Err("nodeinfo_unavailable"),
            500..=599 => None,
            200 => {
                let bytes = reply.body.map_err(|_| "nodeinfo_unavailable")?;
                let data: Value =
                    serde_json::from_slice(&bytes).map_err(|_| "nodeinfo_unavailable")?;
                if discovery {
                    url = nodeinfo::select_link(&data, nodeinfo::LinkPolicy::Public)
                        .map_err(|_| "nodeinfo_unavailable")?
                        .url;
                    continue;
                }
                Some(parse_nodeinfo(&data).map_err(|_| "nodeinfo_unavailable")?)
            }
            _ => return Err("nodeinfo_unavailable"),
        };
        return Ok(Observation {
            alive: info.is_some(),
            response_ms: Some(start.elapsed().as_millis().min(i32::MAX as u128) as i32),
            status: Some(i32::from(status)),
            health_error: info.is_none().then(|| "nodeinfo_http_status".into()),
            checked_at,
            first_failed_at: None,
            nodeinfo: info,
            nodeinfo_error: None,
        });
    }
    Err("nodeinfo_unavailable")
}

pub(crate) async fn collect_scheduled<T: SiteTransport>(
    transport: &T,
    job: &CrawlJob,
    budget: Duration,
) -> Result<Observation, &'static str> {
    tokio::time::timeout(budget, async {
        let domain = canonical_domain(&job.domain).map_err(|_| "probe_policy")?;
        let base = Url::parse(&format!("https://{domain}/")).expect("validated domain");
        let mut result = nodeinfo_probe(transport, &base).await?;
        if job.was_alive && !result.alive {
            let first_failed_at = result.checked_at;
            for _ in 0..RECHECKS {
                tokio::time::sleep(RECHECK_DELAY).await;
                result = nodeinfo_probe(transport, &base).await?;
                if result.alive {
                    return Ok(result);
                }
            }
            result.first_failed_at = Some(first_failed_at);
        }
        Ok(result)
    })
    .await
    .map_err(|_| "collection_timeout")?
}

#[cfg(test)]
async fn collect_images<T: SiteTransport>(
    transport: &T,
    domain: &str,
) -> Result<SiteImages, &'static str> {
    let (base, links) = fetch_homepage(transport, domain).await?;
    images_from_homepage(transport, &base, links).await
}

async fn fetch_homepage<T: SiteTransport>(
    transport: &T,
    domain: &str,
) -> Result<(Url, IconLinks), &'static str> {
    let domain = canonical_domain(domain).map_err(|_| "invalid_domain")?;
    let base = Url::parse(&format!("https://{domain}/")).expect("validated domain");
    let root = transport.get(&base, PAGE_LIMIT).await?;
    if root.status != 200 {
        return Err("homepage_http_status");
    }
    let mut links = icon_links(&root.body?, &root.url);
    if root.url.origin() != base.origin() {
        // Do not copy a redirect target's marketing page to this domain.
        links.description = None;
    }
    Ok((base, links))
}

async fn images_from_homepage<T: SiteTransport>(
    transport: &T,
    base: &Url,
    mut links: IconLinks,
) -> Result<SiteImages, &'static str> {
    let fallback = base.join("/favicon.ico").expect("static path");
    for manifest in std::mem::take(&mut links.manifests).into_iter().take(2) {
        if let Some(Reply {
            url,
            status: 200,
            body: Ok(bytes),
        }) = icon_reply(transport, &manifest, MANIFEST_LIMIT).await
        {
            for candidate in manifest_icon_candidates(&bytes, &url) {
                push_icon_candidate(
                    &mut links,
                    candidate.url,
                    candidate.declared_area,
                    candidate.source_priority,
                );
            }
        }
    }
    let (icon, header) = best_icon(transport, links.icons, links.site_images, fallback).await;
    Ok(SiteImages { icon, header })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;
    struct Fake(HashMap<String, Reply>);
    impl SiteTransport for Fake {
        fn get<'a>(&'a self, url: &'a Url, _: usize) -> FetchFuture<'a> {
            Box::pin(async move { self.0.get(url.as_str()).cloned().ok_or("offline") })
        }
    }
    pub(super) fn job() -> CrawlJob {
        CrawlJob {
            id: uuid::Uuid::new_v4(),
            site_id: uuid::Uuid::new_v4(),
            domain: "social.example.com".into(),
            lease_token: uuid::Uuid::new_v4(),
            needs_icon: false,
            needs_description: false,
            was_alive: false,
            lease_until: None,
        }
    }
    fn valid_png() -> Vec<u8> {
        use std::io::Cursor;

        let mut bytes = Vec::new();
        image::DynamicImage::new_rgba8(32, 32)
            .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
            .unwrap();
        bytes
    }
    #[tokio::test]
    async fn transient_nodeinfo_failure_does_not_become_an_outage() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Sequence(AtomicUsize);
        impl SiteTransport for Sequence {
            fn get<'a>(&'a self, url: &'a Url, _: usize) -> FetchFuture<'a> {
                Box::pin(async move {
                    let body = match (self.0.fetch_add(1, Ordering::Relaxed), url.path()) {
                        (0, "/.well-known/nodeinfo") => return Err("network_error"),
                        (1, "/.well-known/nodeinfo") => br#"{"links":[{"rel":"http://nodeinfo.diaspora.software/ns/schema/2.0","href":"https://social.example.com/nodeinfo/2.0"}]}"#.to_vec(),
                        (2, "/nodeinfo/2.0") => br#"{"version":"2.0"}"#.to_vec(),
                        other => panic!("unexpected request: {other:?}"),
                    };
                    Ok(Reply {
                        url: url.clone(),
                        status: 200,
                        body: Ok(body),
                    })
                })
            }
        }
        let mut job = job();
        job.was_alive = true;
        let result = collect_scheduled(
            &Sequence(AtomicUsize::new(0)),
            &job,
            Duration::from_secs(60),
        )
        .await
        .unwrap();
        assert!(result.alive);
        assert!(result.first_failed_at.is_none());
    }

    #[test]
    fn missing_or_malformed_values_are_unknown_not_zero_or_false() {
        let n=parse_nodeinfo(&json!({"version":"2.0","usage":{"users":{"total":-1,"activeMonth":"12"}},"openRegistrations":"true"})).unwrap();
        assert_eq!(n.users, None);
        assert_eq!(n.active_users, None);
        assert_eq!(n.registration_open, None);
        assert!(parse_nodeinfo(&json!({"version":"3.0"})).is_err());
        let n = parse_nodeinfo(
            &json!({"version":"2.1","usage":{"users":{"total":0}},"openRegistrations":false}),
        )
        .unwrap();
        assert_eq!(n.users, Some(0));
        assert_eq!(n.registration_open, Some(false));
        let n = parse_nodeinfo(
            &json!({"version":"2.1","usage":{"users":{"total":u64::MAX},"localPosts": u64::MAX}}),
        )
        .unwrap();
        assert_eq!(n.users, None);
        assert_eq!(n.posts, None);
    }
    #[tokio::test]
    async fn periodic_probe_uses_only_nodeinfo_and_treats_blocking_as_a_gap() {
        struct Check(u16);
        impl SiteTransport for Check {
            fn get<'a>(&'a self, url: &'a Url, _: usize) -> FetchFuture<'a> {
                Box::pin(async move {
                    let (status, body) = match url.path() {
                        "/.well-known/nodeinfo" => (200, br#"{"links":[{"rel":"http://nodeinfo.diaspora.software/ns/schema/2.0","href":"https://social.example.com/nodeinfo/2.0"}]}"#.to_vec()),
                        "/nodeinfo/2.0" => (self.0, br#"{"version":"2.0","usage":{"users":{"total":17}}}"#.to_vec()),
                        path => panic!("unexpected request: {path}"),
                    };
                    Ok(Reply {
                        url: url.clone(),
                        status,
                        body: Ok(body),
                    })
                })
            }
        }
        let mut site = job();
        site.was_alive = true;
        let budget = Duration::from_millis(250);
        let ok = collect_scheduled(&Check(200), &site, budget).await.unwrap();
        assert!(ok.alive);
        assert_eq!(ok.nodeinfo.unwrap().users, Some(17));
        for status in [403, 404, 501] {
            assert_eq!(
                collect_scheduled(&Check(status), &site, budget)
                    .await
                    .unwrap_err(),
                "nodeinfo_unavailable"
            );
        }
    }
    #[tokio::test]
    async fn unsupported_nodeinfo_never_falls_back_to_the_homepage() {
        struct Discovery(Result<Vec<u8>, &'static str>);
        impl SiteTransport for Discovery {
            fn get<'a>(&'a self, url: &'a Url, _: usize) -> FetchFuture<'a> {
                Box::pin(async move {
                    assert_eq!(url.path(), "/.well-known/nodeinfo");
                    Ok(Reply {
                        url: url.clone(),
                        status: 200,
                        body: self.0.clone(),
                    })
                })
            }
        }
        let root_link = json!({"links": [{
            "rel": "http://nodeinfo.diaspora.software/ns/schema/2.0",
            "href": "https://social.example.com/"
        }]});
        for body in [
            Err("body_too_large"),
            Ok(b"<html>challenge</html>".to_vec()),
            Ok(br#"{"links":[]}"#.to_vec()),
            Ok(root_link.to_string().into_bytes()),
        ] {
            assert_eq!(
                collect_scheduled(&Discovery(body), &job(), Duration::from_secs(1))
                    .await
                    .unwrap_err(),
                "nodeinfo_unavailable"
            );
        }
    }

    #[tokio::test]
    async fn favicon_collection_accepts_safe_svg_and_falls_back_after_bad_svg() {
        let root = Url::parse("https://social.example.com/").unwrap();
        let primary = Url::parse("https://social.example.com/site.svg").unwrap();
        let fallback = Url::parse("https://social.example.com/favicon.ico").unwrap();
        let domain = "social.example.com";
        let svg = b"<svg><style>rect { fill: red }</style><rect/></svg>".to_vec();
        let collected = collect_images(
            &Fake(HashMap::from([
                (
                    root.to_string(),
                    Reply {
                        url: root.clone(),
                        status: 200,
                        body: Ok(b"<link rel='icon' href='/site.svg'>".to_vec()),
                    },
                ),
                (
                    primary.to_string(),
                    Reply {
                        url: primary.clone(),
                        status: 200,
                        body: Ok(svg.clone()),
                    },
                ),
            ])),
            domain,
        )
        .await
        .unwrap();
        assert_eq!(
            collected.icon.as_ref().map(|icon| icon.mime),
            Some("image/svg+xml")
        );
        assert_eq!(collected.icon.unwrap().bytes, svg);

        let collected = collect_images(
            &Fake(HashMap::from([
                (
                    root.to_string(),
                    Reply {
                        url: root,
                        status: 200,
                        body: Ok(b"<link rel='icon' href='/site.svg'>".to_vec()),
                    },
                ),
                (
                    primary.to_string(),
                    Reply {
                        url: primary,
                        status: 200,
                        body: Ok(b"<!DOCTYPE svg><svg/>".to_vec()),
                    },
                ),
                (
                    fallback.to_string(),
                    Reply {
                        url: fallback,
                        status: 200,
                        body: Ok(valid_png()),
                    },
                ),
            ])),
            domain,
        )
        .await
        .unwrap();
        assert_eq!(
            collected.icon.as_ref().map(|icon| icon.mime),
            Some("image/png")
        );
    }
    #[tokio::test]
    async fn favicon_collection_prefers_largest_valid_declared_candidate() {
        use std::io::Cursor;
        fn png(width: u32, height: u32) -> Vec<u8> {
            let mut bytes = Vec::new();
            image::DynamicImage::new_rgba8(width, height)
                .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
                .unwrap();
            bytes
        }

        let root = Url::parse("https://social.example.com/").unwrap();
        let tiny = Url::parse("https://social.example.com/favicon-16.png").unwrap();
        let touch = Url::parse("https://social.example.com/touch-512.png").unwrap();
        let manifest = Url::parse("https://social.example.com/manifest.webmanifest").unwrap();
        let app = Url::parse("https://social.example.com/app-1024.png").unwrap();
        let domain = "social.example.com";
        let selected = png(1024, 1024);
        let collected = collect_images(
            &Fake(HashMap::from([
                (
                    root.to_string(),
                    Reply {
                        url: root,
                        status: 200,
                        body: Ok(b"<link rel='icon' sizes='16x16' href='/favicon-16.png'><link rel='apple-touch-icon' sizes='512x512' href='/touch-512.png'><link rel='manifest' href='/manifest.webmanifest'>".to_vec()),
                    },
                ),
                (
                    tiny.to_string(),
                    Reply { url: tiny, status: 200, body: Ok(png(16, 16)) },
                ),
                (
                    touch.to_string(),
                    Reply { url: touch, status: 200, body: Ok(png(512, 512)) },
                ),
                (
                    manifest.to_string(),
                    Reply {
                        url: manifest,
                        status: 200,
                        body: Ok(br#"{"icons":[{"src":"/app-1024.png","sizes":"1024x1024","type":"image/png"}]}"#.to_vec()),
                    },
                ),
                (
                    app.to_string(),
                    Reply { url: app, status: 200, body: Ok(selected.clone()) },
                ),
            ])),
            domain,
        )
        .await.unwrap();
        assert_eq!(collected.icon.unwrap().bytes, selected);
    }

    #[tokio::test]
    async fn favicon_collection_uses_decoded_area_not_a_lie_in_sizes() {
        use std::io::Cursor;
        fn png(width: u32, height: u32) -> Vec<u8> {
            let mut bytes = Vec::new();
            image::DynamicImage::new_rgba8(width, height)
                .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
                .unwrap();
            bytes
        }

        let root = Url::parse("https://area.example.com/").unwrap();
        let claimed = root.join("/claimed-large.png").unwrap();
        let actual_large = root.join("/actual-large.png").unwrap();
        let large = png(512, 512);
        let domain = "area.example.com";
        let collected = collect_images(
            &Fake(HashMap::from([
                (
                    root.to_string(),
                    Reply {
                        url: root,
                        status: 200,
                        body: Ok(b"<link rel='icon' sizes='4096x4096' href='/claimed-large.png'><link rel='apple-touch-icon' sizes='512x512' href='/actual-large.png'>".to_vec()),
                    },
                ),
                (
                    claimed.to_string(),
                    Reply { url: claimed, status: 200, body: Ok(png(16, 16)) },
                ),
                (
                    actual_large.to_string(),
                    Reply { url: actual_large, status: 200, body: Ok(large.clone()) },
                ),
            ])),
            domain,
        )
        .await.unwrap();
        assert_eq!(collected.icon.unwrap().bytes, large);
    }

    #[tokio::test]
    async fn favicon_collection_rejects_rasters_over_the_shared_decode_limits() {
        use std::io::Cursor;
        fn png(width: u32, height: u32) -> Vec<u8> {
            let mut bytes = Vec::new();
            image::DynamicImage::new_rgba8(width, height)
                .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
                .unwrap();
            bytes
        }

        let root = Url::parse("https://limits.example.com/").unwrap();
        let oversized = root.join("/too-wide.png").unwrap();
        let fallback = root.join("/favicon.ico").unwrap();
        let fallback_bytes = png(32, 32);
        let domain = "limits.example.com";
        let collected = collect_images(
            &Fake(HashMap::from([
                (
                    root.to_string(),
                    Reply {
                        url: root,
                        status: 200,
                        body: Ok(b"<link rel='icon' sizes='4097x1' href='/too-wide.png'>".to_vec()),
                    },
                ),
                (
                    oversized.to_string(),
                    Reply {
                        url: oversized,
                        status: 200,
                        body: Ok(png(4097, 1)),
                    },
                ),
                (
                    fallback.to_string(),
                    Reply {
                        url: fallback,
                        status: 200,
                        body: Ok(fallback_bytes.clone()),
                    },
                ),
            ])),
            domain,
        )
        .await
        .unwrap();
        assert_eq!(collected.icon.unwrap().bytes, fallback_bytes);
    }

    #[tokio::test]
    async fn favicon_collection_times_out_a_candidate_then_tries_fallback() {
        struct Slow(HashMap<String, Reply>);
        impl SiteTransport for Slow {
            fn get<'a>(&'a self, url: &'a Url, _: usize) -> FetchFuture<'a> {
                Box::pin(async move {
                    if url.path() == "/slow.png" {
                        return std::future::pending::<Result<Reply, &'static str>>().await;
                    }
                    self.0.get(url.as_str()).cloned().ok_or("offline")
                })
            }
        }

        let root = Url::parse("https://timeout.example.com/").unwrap();
        let fallback = root.join("/favicon.ico").unwrap();
        let fallback_bytes = valid_png();
        let domain = "timeout.example.com";
        let collected = tokio::time::timeout(
            Duration::from_millis(2_500),
            collect_images(
                &Slow(HashMap::from([
                    (
                        root.to_string(),
                        Reply {
                            url: root,
                            status: 200,
                            body: Ok(b"<link rel='icon' href='/slow.png'>".to_vec()),
                        },
                    ),
                    (
                        fallback.to_string(),
                        Reply {
                            url: fallback,
                            status: 200,
                            body: Ok(fallback_bytes.clone()),
                        },
                    ),
                ])),
                domain,
            ),
        )
        .await
        .expect("bounded candidate fetch must leave time for fallback")
        .unwrap();
        assert_eq!(collected.icon.map(|icon| icon.bytes), Some(fallback_bytes));
    }

    #[tokio::test]
    async fn favicon_collection_always_tries_fallback_after_ranked_candidates_fail() {
        let root = Url::parse("https://fallback.example.com/").unwrap();
        let fallback = root.join("/favicon.ico").unwrap();
        let mut responses = HashMap::new();
        let html = (0..9)
            .map(|index| format!("<link rel='icon' sizes='1024x1024' href='/missing-{index}.png'>"))
            .collect::<String>();
        responses.insert(
            root.to_string(),
            Reply {
                url: root.clone(),
                status: 200,
                body: Ok(html.into_bytes()),
            },
        );
        for index in 0..9 {
            let url = root.join(&format!("/missing-{index}.png")).unwrap();
            responses.insert(
                url.to_string(),
                Reply {
                    url,
                    status: 404,
                    body: Ok(Vec::new()),
                },
            );
        }
        let fallback_bytes = valid_png();
        responses.insert(
            fallback.to_string(),
            Reply {
                url: fallback,
                status: 200,
                body: Ok(fallback_bytes.clone()),
            },
        );
        let domain = "fallback.example.com";
        let collected = collect_images(&Fake(responses), domain).await.unwrap();
        assert_eq!(collected.icon.map(|icon| icon.bytes), Some(fallback_bytes));
    }

    #[test]
    fn icons_use_html_tokens_and_safe_urls_not_remote_content_types() {
        let base = Url::parse("https://social.example.com/sub/").unwrap();
        assert!(safe_link(&base, "/#logo").is_none());
        let links = icon_links(br#"<LINK href='../logo.png' REL='SHORTCUT ICON'>"#, &base);
        assert_eq!(
            links.icons[0].url.as_str(),
            "https://social.example.com/logo.png"
        );
        assert!(icon_links(
            br#"<link rel='icon' href='http://127.0.0.1/private'>"#,
            &base
        )
        .icons
        .is_empty());
        assert!(icon_links(
            br#"<meta property='og:image' content='http://127.0.0.1/private'><meta name='twitter:image' content='javascript:alert(1)'><meta property='og:image' content='data:image/png;base64,AA=='>"#,
            &base
        )
        .site_images
        .is_empty());
        assert_eq!(image_mime(b"<svg onload='alert(1)'/>"), None);
        assert_eq!(image_mime(b"<html>not an icon"), None);
    }

    #[test]
    fn image_mime_preserves_legacy_raster_formats_without_enabling_decoders() {
        // Fixed signatures exercise MIME dispatch, not complete image decoding.
        let signatures: &[(&[u8], &str)] = &[
            (b"\x89PNG\r\n\x1a\n", "image/png"),
            (b"\xff\xd8\xff", "image/jpeg"),
            (b"GIF87a", "image/gif"),
            (b"GIF89a", "image/gif"),
            (b"RIFF\x12\x34\x56\x78WEBP", "image/webp"),
            (b"\0\0\x01\0", "image/x-icon"),
            (b"\0\0\0\x20ftypavif", "image/avif"),
            (b"BM\0\0\0\0", "image/bmp"),
            (b"II*\0", "image/tiff"),
            (b"MM\0*", "image/tiff"),
        ];
        for (bytes, mime) in signatures {
            assert_eq!(image_mime(bytes), Some(*mime));
            assert_eq!(crate::backend::media::image_mime(bytes), Some(*mime));
        }
        for unsupported in [
            b"".as_slice(),
            b"RIFF\0\0\0\0WAVE",
            b"\0\0\0\x20ftypmp42",
            b"<html><img src='/private'></html>",
            b"DDS ",
            b"qoif",
        ] {
            assert_eq!(image_mime(unsupported), None);
        }
    }

    #[tokio::test]
    async fn open_graph_header_does_not_replace_the_identity_icon() {
        use std::io::Cursor;
        fn png(width: u32, height: u32) -> Vec<u8> {
            let mut bytes = Vec::new();
            image::DynamicImage::new_rgba8(width, height)
                .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
                .unwrap();
            bytes
        }

        let root = Url::parse("https://site-image.example.com/").unwrap();
        let card_url = root.join("/preview.png").unwrap();
        let favicon_url = root.join("/favicon.svg").unwrap();
        let card = png(1200, 630);
        let html = b"<meta property='og:image' content='/preview.png'><link rel='icon' href='/favicon.svg'>";
        assert_eq!(
            icon_links(html, &root).site_images[0].url,
            root.join("/preview.png").unwrap()
        );
        assert_eq!(
            crate::backend::media::validation::decoded_raster_dimensions(&card),
            Some((1200, 630))
        );
        assert!(site_image_dimensions_suitable(1200, 630));
        let domain = "site-image.example.com";
        let result = collect_images(
            &Fake(HashMap::from([
                (
                    root.to_string(),
                    Reply {
                        url: root,
                        status: 200,
                        body: Ok(b"<meta property='og:image' content='/preview.png'><link rel='icon' href='/favicon.svg'>".to_vec()),
                    },
                ),
                (
                    card_url.to_string(),
                    Reply {
                        url: card_url,
                        status: 200,
                        body: Ok(card.clone()),
                    },
                ),
                (
                    favicon_url.to_string(),
                    Reply {
                        url: favicon_url,
                        status: 200,
                        body: Ok(b"<svg><circle cx='8' cy='8' r='8'/></svg>".to_vec()),
                    },
                ),
            ])),
            domain,
        )
        .await.unwrap();

        assert_eq!(
            result
                .icon
                .as_ref()
                .map(|icon| (icon.mime, icon.bytes.len())),
            Some((
                "image/svg+xml",
                b"<svg><circle cx='8' cy='8' r='8'/></svg>".len()
            ))
        );
        assert_eq!(result.header.unwrap().bytes, card);
    }

    #[test]
    fn site_images_require_large_usable_aspect_ratio_but_allow_square_and_wide() {
        assert!(site_image_dimensions_suitable(1200, 630));
        assert!(site_image_dimensions_suitable(512, 512));
        assert!(site_image_dimensions_suitable(320, 160));
        assert!(site_image_dimensions_suitable(200, 200));
        assert!(!site_image_dimensions_suitable(159, 512));
        assert!(!site_image_dimensions_suitable(160, 159));
        assert!(!site_image_dimensions_suitable(400, 700));
        assert!(!site_image_dimensions_suitable(1200, 300));
        assert!(!site_image_dimensions_suitable(199, 199));
    }

    #[tokio::test]
    async fn unsuitable_or_malformed_metadata_images_fall_back_to_real_icons() {
        use std::io::Cursor;
        fn png(width: u32, height: u32) -> Vec<u8> {
            let mut bytes = Vec::new();
            image::DynamicImage::new_rgba8(width, height)
                .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
                .unwrap();
            bytes
        }

        let root = Url::parse("https://fallback-shapes.example.com/").unwrap();
        let mut entries = Vec::new();
        let mut html = String::new();
        for (path, bytes) in [
            ("/portrait.png", png(400, 700)),
            ("/banner.png", png(1200, 300)),
            ("/small.png", png(159, 512)),
            ("/malformed.png", b"not an image".to_vec()),
        ] {
            let url = root.join(path).unwrap();
            html.push_str(&format!("<meta property='og:image' content='{path}'>"));
            entries.push((
                url.to_string(),
                Reply {
                    url,
                    status: 200,
                    body: Ok(bytes),
                },
            ));
        }
        let icon_url = root.join("/touch.png").unwrap();
        let icon = png(64, 64);
        html.push_str("<link rel='apple-touch-icon' href='/touch.png'>");
        entries.push((
            icon_url.to_string(),
            Reply {
                url: icon_url,
                status: 200,
                body: Ok(icon.clone()),
            },
        ));
        entries.push((
            root.to_string(),
            Reply {
                url: root.clone(),
                status: 200,
                body: Ok(html.into_bytes()),
            },
        ));
        let fallback = root.join("/favicon.ico").unwrap();
        entries.push((
            fallback.to_string(),
            Reply {
                url: fallback,
                status: 404,
                body: Ok(Vec::new()),
            },
        ));
        let domain = "fallback-shapes.example.com";

        let result = collect_images(&Fake(HashMap::from_iter(entries)), domain)
            .await
            .unwrap();
        assert_eq!(
            result.icon.as_ref().map(|icon| icon.bytes.as_slice()),
            Some(icon.as_slice())
        );
    }

    #[tokio::test]
    async fn metadata_candidate_overflow_keeps_candidate_budget_and_favicon_fallback() {
        let root = Url::parse("https://meta-budget.example.com/").unwrap();
        let mut html = String::new();
        let mut entries = Vec::new();
        for index in 0..9 {
            let path = format!("/share-{index}.png");
            html.push_str(&format!("<meta property='og:image' content='{path}'>"));
            let url = root.join(&path).unwrap();
            entries.push((
                url.to_string(),
                Reply {
                    url,
                    status: 404,
                    body: Ok(Vec::new()),
                },
            ));
        }
        let icon = root.join("/favicon-32.png").unwrap();
        html.push_str("<link rel='icon' sizes='32x32' href='/favicon-32.png'>");
        entries.push((
            icon.to_string(),
            Reply {
                url: icon,
                status: 404,
                body: Ok(Vec::new()),
            },
        ));
        entries.push((
            root.to_string(),
            Reply {
                url: root.clone(),
                status: 200,
                body: Ok(html.into_bytes()),
            },
        ));
        let fallback = root.join("/favicon.ico").unwrap();
        let fallback_bytes = valid_png();
        entries.push((
            fallback.to_string(),
            Reply {
                url: fallback,
                status: 200,
                body: Ok(fallback_bytes.clone()),
            },
        ));
        let domain = "meta-budget.example.com";

        let result = collect_images(&Fake(HashMap::from_iter(entries)), domain)
            .await
            .unwrap();
        assert_eq!(result.icon.map(|icon| icon.bytes), Some(fallback_bytes));
    }

    #[tokio::test]
    async fn image_roles_support_header_only_icon_only_absent_and_duplicate_urls() {
        let root = Url::parse("https://roles.example.com/").unwrap();
        let mut bytes = Vec::new();
        image::DynamicImage::new_rgba8(800, 420)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .unwrap();
        for (html, icon, header) in [
            (
                "<meta property='og:image' content='/same.png'>",
                false,
                true,
            ),
            ("<link rel='icon' href='/same.png'>", true, false),
            (
                "<meta property='og:image' content='/same.png'><link rel='icon' href='/same.png'>",
                true,
                false,
            ),
            ("", false, false),
        ] {
            let fake = Fake(HashMap::from([
                (
                    root.to_string(),
                    Reply {
                        url: root.clone(),
                        status: 200,
                        body: Ok(html.as_bytes().to_vec()),
                    },
                ),
                (
                    root.join("/same.png").unwrap().to_string(),
                    Reply {
                        url: root.join("/same.png").unwrap(),
                        status: 200,
                        body: Ok(bytes.clone()),
                    },
                ),
            ]));
            let domain = "roles.example.com";
            let result = collect_images(&fake, domain).await.unwrap();
            assert_eq!(result.icon.is_some(), icon, "icon role for {html}");
            assert_eq!(result.header.is_some(), header, "header role for {html}");
        }
    }
}
