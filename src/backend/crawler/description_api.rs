//! Fixed, read-only public instance-summary APIs. Never follow URLs in the
//! response or use a description as evidence of account/server ownership.
//! API references: https://docs.joinmastodon.org/methods/instance/
//! https://docs.joinmastodon.org/entities/Instance/
//! https://docs.joinmastodon.org/entities/V1_Instance/
//! https://misskey-hub.net/en/docs/for-developers/api/token/
use super::{canonical_domain, read_body, PAGE_LIMIT};
use crate::backend::directory::InstanceApi;
use crate::backend::federation::transport::{pinned_request, safe_url};
use reqwest::Method;
use serde_json::{json, Value};
use std::{future::Future, time::Duration};
use url::Url;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Endpoint {
    InstanceV2,
    InstanceV1,
    Meta,
}

impl Endpoint {
    fn path(self) -> &'static str {
        match self {
            Self::InstanceV2 => "/api/v2/instance",
            Self::InstanceV1 => "/api/v1/instance",
            Self::Meta => "/api/meta",
        }
    }

    fn method(self) -> Method {
        match self {
            Self::InstanceV2 | Self::InstanceV1 => Method::GET,
            Self::Meta => Method::POST,
        }
    }

    fn payload(self) -> Option<Value> {
        match self {
            Self::Meta => Some(json!({"detail": false})),
            _ => None,
        }
    }
}

struct ApiReply {
    status: u16,
    body: Vec<u8>,
}

/// Only consult the fixed API family selected from observed software identity.
/// None means unsupported or no summary field. Some("") preserves an explicit
/// empty description; the caller decides whether it replaces an older value.
pub(super) async fn fetch(domain: &str, software: &str) -> Result<Option<String>, &'static str> {
    let Some(family) = InstanceApi::for_software(software) else {
        return Ok(None);
    };
    let domain = canonical_domain(domain).map_err(|_| "description_api_unsafe_url")?;
    let base = safe_url(&format!("https://{domain}/")).map_err(|_| "description_api_unsafe_url")?;
    // One deadline covers DNS, requests, both possible Mastodon endpoints,
    // body reading and decoding. A timeout never initiates another request.
    tokio::time::timeout(
        Duration::from_secs(10),
        fetch_with(family, |endpoint| request(&base, endpoint)),
    )
    .await
    .map_err(|_| "description_api_timeout")?
}

async fn request(base: &Url, endpoint: Endpoint) -> Result<ApiReply, &'static str> {
    // A static absolute path under the already validated host, not any URL
    // advertised by that instance or its API response.
    let url = base
        .join(endpoint.path())
        .map_err(|_| "description_api_unsafe_url")?;
    let mut request = pinned_request(endpoint.method(), &url)
        .await
        .map_err(|_| "description_api_unreachable")?
        .header("accept", "application/json")
        .header("user-agent", "fediverse.kr/2 site-directory");
    if let Some(payload) = endpoint.payload() {
        request = request.json(&payload);
    }
    let mut response = request.send().await.map_err(|error| {
        if error.is_timeout() {
            "description_api_timeout"
        } else {
            "description_api_network"
        }
    })?;
    let status = response.status().as_u16();
    if status == 429 || (status == 503 && response.headers().contains_key("retry-after")) {
        return Err("upstream_backoff");
    }
    // pinned_request disables redirects and ambient proxies. Never consume
    // a redirect or error response body.
    let body = if status == 200 {
        read_body(&mut response, PAGE_LIMIT).await?
    } else {
        Vec::new()
    };
    Ok(ApiReply { status, body })
}

async fn fetch_with<F, Fut>(
    family: InstanceApi,
    mut request: F,
) -> Result<Option<String>, &'static str>
where
    F: FnMut(Endpoint) -> Fut,
    Fut: Future<Output = Result<ApiReply, &'static str>>,
{
    let mut endpoint = match family {
        InstanceApi::Mastodon => Endpoint::InstanceV2,
        InstanceApi::Misskey => Endpoint::Meta,
    };
    let mut reply = request(endpoint).await?;
    if endpoint == Endpoint::InstanceV2 && matches!(reply.status, 404 | 405 | 501) {
        endpoint = Endpoint::InstanceV1;
        reply = request(endpoint).await?;
    }
    match reply.status {
        200 => {}
        404 | 405 | 501 => return Ok(None),
        429 => return Err("upstream_backoff"),
        300..=399 => return Err("description_api_redirect"),
        _ => return Err("description_api_status"),
    }
    let document: Value =
        serde_json::from_slice(&reply.body).map_err(|_| "description_api_invalid_json")?;
    if !document.is_object() {
        return Err("description_api_invalid_data");
    }
    description(endpoint, &document)
}

fn field<'a>(document: &'a Value, key: &str) -> Result<Option<&'a str>, &'static str> {
    match document.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if !value.contains('\0') => Ok(Some(value.trim())),
        Some(_) => Err("description_api_invalid_data"),
    }
}

fn description(endpoint: Endpoint, document: &Value) -> Result<Option<String>, &'static str> {
    let short = if endpoint == Endpoint::InstanceV1 {
        field(document, "short_description")?
    } else {
        None
    };
    // V1 short_description is preferred; fall back to description in the
    // same response if the short field is absent or empty. The latter may
    // contain HTML and remains untrusted text; no rendering/HTML fetch here.
    let text = match short {
        Some(text) if !text.is_empty() => Some(text),
        _ => field(document, "description")?.or(short),
    };
    Ok(text.map(str::to_owned))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    fn reply(status: u16, document: Value) -> Result<ApiReply, &'static str> {
        Ok(ApiReply {
            status,
            body: serde_json::to_vec(&document).unwrap(),
        })
    }

    async fn fixture(
        family: InstanceApi,
        expected: Vec<(Endpoint, Result<ApiReply, &'static str>)>,
    ) -> Result<Option<String>, &'static str> {
        let mut expected = VecDeque::from(expected);
        let result = fetch_with(family, |endpoint| {
            let (wanted, result) = expected.pop_front().expect("unexpected API request");
            assert_eq!(endpoint, wanted);
            std::future::ready(result)
        })
        .await;
        assert!(expected.is_empty(), "missing API request");
        result
    }

    #[test]
    fn fixed_endpoints_never_send_tokens_or_remote_targets() {
        for (endpoint, path) in [
            (Endpoint::InstanceV1, "/api/v1/instance"),
            (Endpoint::InstanceV2, "/api/v2/instance"),
        ] {
            assert_eq!(endpoint.method(), Method::GET);
            assert_eq!(endpoint.path(), path);
            assert_eq!(endpoint.payload(), None);
        }
        assert_eq!(Endpoint::Meta.method(), Method::POST);
        assert_eq!(Endpoint::Meta.path(), "/api/meta");
        assert_eq!(Endpoint::Meta.payload(), Some(json!({"detail": false})));
    }

    #[tokio::test]
    async fn mastodon_prefers_v2_and_only_falls_back_on_unsupported_status() {
        let result = fixture(
            InstanceApi::Mastodon,
            vec![(
                Endpoint::InstanceV2,
                reply(
                    200,
                    json!({
                        "description": "  server summary  ",
                        "short_description": "not selected",
                        "url": "https://other.example.org/"
                    }),
                ),
            )],
        )
        .await;
        assert_eq!(result, Ok(Some("server summary".into())));
        for unavailable in [404, 405, 501] {
            let result = fixture(
                InstanceApi::Mastodon,
                vec![
                    (Endpoint::InstanceV2, reply(unavailable, Value::Null)),
                    (
                        Endpoint::InstanceV1,
                        reply(
                            200,
                            json!({
                                "short_description": " short ",
                                "description": "<p>long</p>"
                            }),
                        ),
                    ),
                ],
            )
            .await;
            assert_eq!(result, Ok(Some("short".into())));
        }
        for status in [301, 302, 401, 403, 429, 500, 503] {
            assert!(fixture(
                InstanceApi::Mastodon,
                vec![(Endpoint::InstanceV2, reply(status, Value::Null)),]
            )
            .await
            .is_err());
        }
        assert_eq!(
            fixture(
                InstanceApi::Mastodon,
                vec![(Endpoint::InstanceV2, reply(200, json!({})))],
            )
            .await,
            Ok(None)
        );
        assert_eq!(
            fixture(
                InstanceApi::Mastodon,
                vec![
                    (Endpoint::InstanceV2, reply(404, Value::Null)),
                    (Endpoint::InstanceV1, reply(404, Value::Null)),
                ],
            )
            .await,
            Ok(None)
        );
        assert_eq!(
            fixture(
                InstanceApi::Mastodon,
                vec![(Endpoint::InstanceV2, Err("description_api_timeout")),]
            )
            .await,
            Err("description_api_timeout")
        );
    }

    #[tokio::test]
    async fn misskey_uses_only_meta_and_absence_does_not_probe_another_endpoint() {
        for (body, expected) in [
            (json!({"description":"  example  "}), Some("example".into())),
            (json!({"description":""}), Some(String::new())),
            (json!({"description":null}), None),
            (json!({"name":"irrelevant"}), None),
        ] {
            assert_eq!(
                fixture(
                    InstanceApi::Misskey,
                    vec![(Endpoint::Meta, reply(200, body)),]
                )
                .await,
                Ok(expected)
            );
        }
        assert_eq!(
            fixture(
                InstanceApi::Misskey,
                vec![(Endpoint::Meta, reply(404, Value::Null)),]
            )
            .await,
            Ok(None)
        );
        for body in [
            json!({"description":false}),
            json!({"description":"\0"}),
            json!([]),
        ] {
            assert_eq!(
                fixture(
                    InstanceApi::Misskey,
                    vec![(Endpoint::Meta, reply(200, body)),]
                )
                .await,
                Err("description_api_invalid_data")
            );
        }
    }

    #[tokio::test]
    async fn v1_extended_text_and_explicit_empty_are_not_silently_dropped() {
        for (body, expected) in [
            (
                json!({"short_description":"","description":"<p>summary</p>"}),
                Some("<p>summary</p>".into()),
            ),
            (
                json!({"short_description":" ","description":null}),
                Some(String::new()),
            ),
            (json!({}), None),
        ] {
            assert_eq!(
                fixture(
                    InstanceApi::Mastodon,
                    vec![
                        (Endpoint::InstanceV2, reply(404, Value::Null)),
                        (Endpoint::InstanceV1, reply(200, body)),
                    ]
                )
                .await,
                Ok(expected)
            );
        }
        assert_eq!(
            fixture(
                InstanceApi::Mastodon,
                vec![(
                    Endpoint::InstanceV2,
                    Ok(ApiReply {
                        status: 200,
                        body: b"not json".to_vec()
                    })
                ),]
            )
            .await,
            Err("description_api_invalid_json")
        );
    }
}
