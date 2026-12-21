//! Outbound OAuth client. Neither a remote user nor the browser supplies an API origin.
use reqwest::{redirect::Policy, Client, RequestBuilder};
use serde_json::{json, Value};
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Bot {
    Auth,
    News,
    Ping,
}
impl Bot {
    fn identity(self) -> (&'static str, &'static str) {
        match self {
            Self::Auth => ("auth", "FEDKR_AP_AUTH_TOKEN"),
            Self::News => ("news", "FEDKR_AP_NEWS_TOKEN"),
            Self::Ping => ("ping", "FEDKR_AP_PING_TOKEN"),
        }
    }
    fn token(self) -> Option<String> {
        std::env::var(self.identity().1)
            .ok()
            .filter(|v| !v.is_empty() && v.bytes().all(|c| c.is_ascii_graphic()))
    }
}
pub(crate) fn enabled(bot: Bot) -> bool {
    bot.token().is_some()
}
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SendError {
    Transient,
    Permanent,
}
impl SendError {
    pub(crate) fn retryable(&self) -> bool {
        *self == Self::Transient
    }
}
use SendError::{Permanent, Transient};

async fn response(request: RequestBuilder) -> Result<Value, SendError> {
    let mut res = request.send().await.map_err(|_| Transient)?;
    let status = res.status();
    if !status.is_success() {
        return Err(
            if status.is_server_error() || matches!(status.as_u16(), 408 | 429) {
                Transient
            } else {
                Permanent
            },
        );
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(|_| Transient)? {
        if bytes.len() + chunk.len() > 512 * 1024 {
            return Err(Permanent);
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| Permanent)
}

struct Sender<'a> {
    client: Client,
    base: &'a str,
    domain: &'a str,
    token: &'a str,
}
impl Sender<'_> {
    async fn post(
        &self,
        bot: Bot,
        recipient: Option<(&str, &str)>,
        text: &str,
        key: &str,
    ) -> Result<String, SendError> {
        if matches!(bot, Bot::News | Bot::Ping) != recipient.is_none()
            || text.contains('@')
            || text.trim().is_empty()
            || text.len() > 3000
            || key.is_empty()
            || key.len() > 128
            || !key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        {
            return Err(Permanent);
        }
        let get = |path: &str| {
            self.client
                .get(format!("{}{path}", self.base))
                .bearer_auth(self.token)
        };
        let account = response(get("/api/v1/accounts/verify_credentials")).await?;
        let who = bot.identity().0;
        let sender_id = account["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(Permanent)?;
        if account["acct"] != who || account["bot"] != true {
            return Err(Permanent);
        }
        let mut body = json!({"visibility":"unlisted","content_type":"text/plain","status":text,"sensitive":false});
        let mut target = None;
        if let Some((handle, actor)) = recipient {
            let parsed = super::federation::webfinger::AccountHandle::parse(handle)
                .map_err(|_| Permanent)?;
            if parsed.display() != handle || handle.len() > 512 || actor.is_empty() {
                return Err(Permanent);
            }
            let full = handle.strip_prefix('@').ok_or(Permanent)?;
            let (name, host) = full.split_once('@').ok_or(Permanent)?;
            let acct = if host.eq_ignore_ascii_case(self.domain) {
                name
            } else {
                full
            };
            let result = response(get("/api/v2/search").query(&[
                ("type", "accounts"),
                ("resolve", "true"),
                ("q", handle),
                ("limit", "10"),
            ]))
            .await?;
            let mut matching = result["accounts"]
                .as_array()
                .ok_or(Permanent)?
                .iter()
                .filter(|a| {
                    a["acct"]
                        .as_str()
                        .is_some_and(|v| v.eq_ignore_ascii_case(acct))
                });
            let found = matching.next().ok_or(Permanent)?;
            if matching.next().is_some()
                || found["pleroma"]["ap_id"] != actor
                || found["suspended"] == true
            {
                return Err(Permanent);
            }
            let id = found["id"]
                .as_str()
                .filter(|id| !id.is_empty() && *id != sender_id)
                .ok_or(Permanent)?;
            // Akkoma's explicit `to` list takes nicknames, NOT account IDs or actor URLs.
            // Do not rely on the post text parser to select a single recipient.
            let exact = found["acct"].as_str().ok_or(Permanent)?;
            body["status"] = json!(format!("@{exact} {text}"));
            body["visibility"] = json!("direct");
            body["to"] = json!([exact]);
            target = Some(id.to_owned());
        }
        let posted = response(
            self.client
                .post(format!("{}/api/v1/statuses", self.base))
                .bearer_auth(self.token)
                .header("Idempotency-Key", key)
                .json(&body),
        )
        .await?;
        let mentions = posted["mentions"].as_array().ok_or(Permanent)?;
        let correct = match target {
            Some(id) => mentions.len() == 1 && mentions[0]["id"] == id,
            None => mentions.is_empty(),
        };
        if !correct
            || posted["visibility"] != body["visibility"]
            || posted["account"]["id"] != sender_id
            || posted["account"]["acct"] != who
        {
            return Err(Permanent);
        }
        posted["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or(Permanent)
    }
}
fn builder() -> reqwest::ClientBuilder {
    Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(4))
        .timeout(Duration::from_secs(15))
        .user_agent("fediverse.kr/1 (OAuth service)")
}
pub(crate) async fn send(
    bot: Bot,
    recipient: Option<(&str, &str)>,
    text: &str,
    key: &str,
) -> Result<String, SendError> {
    let token = bot.token().ok_or(Permanent)?;
    let sender = Sender {
        client: builder().https_only(true).build().map_err(|_| Permanent)?,
        base: "https://ap.fediverse.kr",
        domain: "ap.fediverse.kr",
        token: &token,
    };
    sender.post(bot, recipient, text, key).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn no_public_fallback_or_extra_mentions() {
        let client = Sender {
            client: builder().build().unwrap(),
            base: "http://127.0.0.1:1",
            domain: "localhost",
            token: "",
        };
        for (bot, to, text) in [
            (Bot::News, None, "@injected"),
            (Bot::Auth, None, "private"),
            (Bot::News, Some(("@n@example.org", "x")), "news"),
            (Bot::Ping, Some(("@n@example.org", "x")), "outage"),
        ] {
            assert_eq!(client.post(bot, to, text, "test").await, Err(Permanent));
        }
    }
    #[tokio::test]
    #[ignore = "requires isolated no-egress Akkoma fixture on loopback with synthetic accounts"]
    async fn isolated_akkoma_delivery() {
        let port = std::env::var("FEDKR_TEST_AP_PORT")
            .unwrap()
            .parse::<u16>()
            .unwrap();
        let base = format!("http://127.0.0.1:{port}");
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::HOST,
            "ak.example.org:4000".parse().unwrap(),
        );
        let client = builder().default_headers(headers).build().unwrap();
        let actor = std::env::var("FEDKR_TEST_AP_ACTOR").unwrap();
        let to = Some(("@ping@ak.example.org", actor.as_str()));
        for (bot, kind) in [
            (Bot::Auth, None),
            (Bot::News, None),
            (Bot::Ping, Some("outage")),
            (Bot::Ping, Some("recovery")),
        ] {
            let text = kind
                .map(|kind| {
                    use crate::backend::alerts::Delivery;
                    Delivery {
                        channel: "ping".into(),
                        event_type: kind.into(),
                        subject: "probe.example.org".into(),
                        outage_started_at: Some("2026-12-14T05:10:00Z".parse().unwrap()),
                        recovered_at: Some("2026-12-14T05:45:00Z".parse().unwrap()),
                    }
                    .message()
                    .unwrap()
                })
                .unwrap_or_else(|| "OAuth 연동 확인".to_string());
            let token = std::env::var(format!("TEST_{}", bot.identity().1)).unwrap();
            let c = Sender {
                client: client.clone(),
                base: &base,
                domain: "ak.example.org",
                token: &token,
            };
            let key = uuid::Uuid::new_v4().to_string();
            let target = if matches!(bot, Bot::News | Bot::Ping) {
                None
            } else {
                to
            };
            if target.is_some() {
                assert_eq!(
                    c.post(
                        bot,
                        Some(("@ping@ak.example.org", "https://wrong.example/")),
                        "probe",
                        &key
                    )
                    .await,
                    Err(Permanent)
                );
            }
            let id = c.post(bot, target, &text, &key).await.unwrap();
            assert_eq!(c.post(bot, target, &text, &key).await.unwrap(), id);
            let url = format!("{base}/api/v1/statuses/{id}");
            let received = response(
                client
                    .get(&url)
                    .bearer_auth(std::env::var("TEST_PING_READ").unwrap()),
            )
            .await
            .unwrap();
            let expected = if target.is_some() {
                format!("@ping {text}")
            } else {
                text
            };
            // Akkoma drops <br/> in text/plain. Check the visible lines in HTML
            // without adding link targets to auto-linked domains.
            if kind.is_some() {
                let rendered = html2text::from_read_with_decorator(
                    received["content"].as_str().unwrap().as_bytes(),
                    8_000,
                    html2text::render::TrivialDecorator::new(),
                )
                .unwrap();
                assert_eq!(
                    rendered.lines().collect::<Vec<_>>(),
                    expected.lines().collect::<Vec<_>>()
                );
            }
            assert_eq!(
                received["pleroma"]["content"]["text/plain"],
                expected.replace('\n', "")
            );
            assert_eq!(received["account"]["acct"], bot.identity().0);
            assert_eq!(
                received["visibility"],
                match bot {
                    Bot::News | Bot::Ping => "unlisted",
                    Bot::Auth => "direct",
                }
            );
            assert_eq!(
                client.get(url).send().await.unwrap().status().as_u16(),
                if target.is_some() { 404 } else { 200 }
            );
        }
    }
}
