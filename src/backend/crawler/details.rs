//! Enrich the existing health observation. No independent scheduler or retries.
use super::{fetch_homepage, images_from_homepage, SiteTransport};
use crate::backend::directory::{CrawlJob, Observation, SiteImages};
use tokio::time::{timeout_at, Instant};

/// A transport failure is not evidence that an administrator cleared the
/// description. Only a successful response can explicitly signal deletion.
pub(super) fn description(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.contains('\0')).then(|| value.to_owned())
}

pub(crate) async fn refresh<T: SiteTransport>(
    transport: &T,
    job: &CrawlJob,
    health: &mut Result<Observation, &'static str>,
    deadline: Instant,
) -> Option<Result<SiteImages, &'static str>> {
    if Instant::now() >= deadline || (!job.needs_icon && !job.needs_description) {
        return None;
    }
    let mut info = match health {
        Ok(observation) if observation.alive => observation.nodeinfo.as_mut(),
        Err("nodeinfo_unavailable") => None,
        _ => return None,
    };
    let mut read_meta = false;
    if let Some(n) = info.as_deref_mut().filter(|_| job.needs_description) {
        n.description_checked = true;
        if n.description.as_ref().is_none_or(String::is_empty) {
            // A missing NodeInfo field is not a deletion. Try at most one
            // known family, and do not pound a server that asks us to wait.
            let result = match n.software.as_deref() {
                Some(software) => {
                    timeout_at(deadline, transport.description_api(&job.domain, software))
                        .await
                        .unwrap_or(Err("description_api_timeout"))
                }
                None => Ok(None),
            };
            match result {
                Ok(text) => {
                    if let Some(text) = text {
                        n.description = description(&text);
                    }
                    read_meta = n.description.as_ref().is_none_or(String::is_empty);
                }
                Err(_) => {
                    n.description = None;
                    return None;
                }
            }
        }
    }
    if !read_meta && !job.needs_icon {
        return None;
    }
    if Instant::now() >= deadline {
        if read_meta {
            if let Some(n) = info {
                n.description = None;
            }
        }
        return None;
    }
    let homepage = timeout_at(deadline, fetch_homepage(transport, &job.domain))
        .await
        .unwrap_or(Err("image_timeout"));
    let (base, mut links) = match homepage {
        Ok(result) => result,
        Err(error) => {
            if read_meta {
                if let Some(n) = info {
                    n.description = None;
                }
            }
            return job.needs_icon.then_some(Err(error));
        }
    };
    if read_meta {
        if let Some(n) = info {
            n.description = links.description.take().or_else(|| n.description.take());
        }
    }
    if !job.needs_icon {
        return None;
    }
    Some(
        timeout_at(deadline, images_from_homepage(transport, &base, links))
            .await
            .unwrap_or(Err("image_timeout")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::crawler::{parse_nodeinfo, FetchFuture, Reply};
    use serde_json::json;
    use std::{sync::Mutex, time::Duration};
    use url::Url;

    struct Site {
        api: Result<Option<&'static str>, &'static str>,
        calls: Mutex<Vec<String>>,
    }

    impl SiteTransport for Site {
        fn get<'a>(&'a self, url: &'a Url, _: usize) -> FetchFuture<'a> {
            Box::pin(async move {
                self.calls.lock().unwrap().push(url.path().to_owned());
                let html = r#"<head>
                    <script>const x = '<meta property="og:description" content="wrong">';</script>
                    <meta name="description" content="short">
                    <meta property="og:description" content="Dogs &amp; Cats">
                    </head><body>not a description</body>"#;
                match url.path() {
                    "/" => Ok(Reply {
                        url: url.clone(),
                        status: 200,
                        body: Ok(html.as_bytes().to_vec()),
                    }),
                    "/favicon.ico" => Err("absent"),
                    _ => panic!("unexpected fetch"),
                }
            })
        }

        fn description_api<'a>(
            &'a self,
            _: &'a str,
            software: &'a str,
        ) -> FetchFuture<'a, Option<String>> {
            Box::pin(async move {
                self.calls.lock().unwrap().push(software.to_owned());
                self.api.map(|value| value.map(str::to_owned))
            })
        }
    }

    async fn observe(
        node: Option<&str>,
        api: Result<Option<&'static str>, &'static str>,
        due: bool,
        icon: bool,
    ) -> (Option<String>, Vec<String>) {
        let mut job = crate::backend::crawler::tests::job();
        job.needs_description = due;
        job.needs_icon = icon;
        let site = Site {
            api,
            calls: Mutex::default(),
        };
        let mut observed = Observation::failed("fixture");
        observed.alive = true;
        observed.nodeinfo = Some(
            parse_nodeinfo(&json!({
                "version":"2.1", "software":{"name":"misskey"}, "metadata":{"nodeDescription":node}
            }))
            .unwrap(),
        );
        let mut health = Ok(observed);
        let _ = refresh(
            &site,
            &job,
            &mut health,
            Instant::now() + Duration::from_secs(5),
        )
        .await;
        let observed = health.unwrap();
        assert!(observed.alive);
        let info = observed.nodeinfo.unwrap();
        assert_eq!(info.description_checked, due);
        (info.description, site.calls.into_inner().unwrap())
    }

    #[tokio::test]
    async fn daily_refresh_uses_first_available_source_and_shares_one_homepage() {
        let long = "가".repeat(3_000);
        let (text, calls) = observe(Some(&long), Ok(Some("unused")), true, false).await;
        assert_eq!(text.as_deref(), Some(long.as_str()));
        assert!(calls.is_empty());
        let (text, calls) = observe(None, Ok(Some("instance API")), true, false).await;
        assert_eq!(text.as_deref(), Some("instance API"));
        assert_eq!(calls, ["misskey"]);
        let (text, calls) = observe(None, Ok(None), true, false).await;
        assert_eq!(text.as_deref(), Some("Dogs & Cats"));
        assert_eq!(calls, ["misskey", "/"]);
        let (text, calls) = observe(None, Ok(None), true, true).await;
        assert_eq!(text.as_deref(), Some("Dogs & Cats"));
        assert_eq!(calls, ["misskey", "/", "/favicon.ico"]);
    }

    #[tokio::test]
    async fn cooldown_and_rate_limiting_never_cause_extra_requests() {
        assert!(observe(None, Ok(None), false, false).await.1.is_empty());
        let (text, calls) = observe(None, Err("upstream_backoff"), true, true).await;
        assert!(text.is_none());
        assert_eq!(calls, ["misskey"]);
        let (text, calls) = observe(None, Ok(Some("unused")), false, true).await;
        assert!(text.is_none());
        assert_eq!(calls, ["/", "/favicon.ico"]);
    }
}
