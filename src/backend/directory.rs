//! Site directory domain: editorial text is not crawler-owned data.
use chrono::{DateTime, Utc};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InstanceApi {
    Mastodon,
    Misskey,
}
impl InstanceApi {
    // Not the member-editable software catalog: a fixed compatibility allowlist.
    pub(crate) fn for_software(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "mastodon" | "hometown" | "glitch-soc" | "fedibird" | "kmyblue" | "pleroma"
            | "akkoma" | "gotosocial" => Some(Self::Mastodon),
            "misskey" | "firefish" | "iceshrimp" | "sharkey" | "cherrypick" | "foundkey"
            | "calckey" | "catodon" | "meisskey" => Some(Self::Misskey),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct CrawlJob {
    pub id: Uuid,
    pub site_id: Uuid,
    pub domain: String,
    pub lease_token: Uuid,
    pub needs_icon: bool,
    pub needs_description: bool,
    pub was_alive: bool,
    pub lease_until: Option<DateTime<Utc>>,
}
#[derive(Clone, Debug, Default)]
pub struct NodeInfo {
    pub software: Option<String>,
    pub version: Option<String>,
    pub name: Option<String>,
    /// A missing (None) observation is not a deletion. An explicitly empty
    /// string clears the observed value on a completed refresh.
    pub description: Option<String>,
    pub description_checked: bool,
    pub registration_open: Option<bool>,
    pub users: Option<i64>,
    pub active_users: Option<i64>,
    pub posts: Option<i64>,
}
#[derive(Clone, Debug)]
pub struct Icon {
    pub mime: &'static str,
    pub bytes: Vec<u8>,
}
#[derive(Clone, Debug)]
pub struct Observation {
    pub alive: bool,
    pub response_ms: Option<i32>,
    pub status: Option<i32>,
    pub health_error: Option<String>,
    pub checked_at: DateTime<Utc>,
    /// First failed NodeInfo observation when this check needed confirmation.
    pub first_failed_at: Option<DateTime<Utc>>,
    pub nodeinfo: Option<NodeInfo>,
    pub nodeinfo_error: Option<String>,
}
#[derive(Clone, Debug, Default)]
pub struct SiteImages {
    pub icon: Option<Icon>,
    pub header: Option<Icon>,
}
impl Observation {
    pub fn failed(error: &str) -> Self {
        Self {
            alive: false,
            response_ms: None,
            status: None,
            health_error: Some(error.to_owned()),
            checked_at: Utc::now(),
            first_failed_at: None,
            nodeinfo: None,
            nodeinfo_error: None,
        }
    }
}

/// For controlled imports only; no public registration or editing policy yet.
pub fn canonical_domain(input: &str) -> Result<String, &'static str> {
    let url = super::federation::transport::safe_url(&format!("https://{input}/"))
        .map_err(|_| "Invalid public site domain")?;
    if url.path() != "/" || url.query().is_some() || input.contains(['/', ':', '@', '?', '#']) {
        return Err("Supply a domain, not a URL");
    }
    Ok(url.domain().ok_or("Missing site domain")?.to_owned())
}
