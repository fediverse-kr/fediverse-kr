use super::*;
use crate::backend::{db::fixtures, directory::Icon};
use chrono::{Duration, Utc};

fn png(w: u32, h: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    image::DynamicImage::new_rgba8(w, h)
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .unwrap();
    bytes
}

#[test]
fn identity_icon_quality_does_not_treat_a_header_as_a_better_logo() {
    let favicon = b"<svg><circle cx='8' cy='8' r='8'/></svg>";
    assert!(!can_refresh_icon(
        "image/png",
        &png(1200, 630),
        "image/svg+xml",
        favicon
    ));
    assert!(!can_refresh_icon(
        "image/png",
        &png(32, 32),
        "image/svg+xml",
        favicon
    ));
    assert!(can_refresh_icon(
        "image/svg+xml",
        favicon,
        "image/png",
        &png(1200, 630)
    ));
    assert!(!can_refresh_icon(
        "image/png",
        b"broken",
        "image/svg+xml",
        favicon
    ));
}

#[tokio::test]
#[ignore = "requires isolated FEDKR_TEST_DATABASE_URL"]
async fn site_image_policy_finishes_empty_results_once_and_owner_can_retry() {
    let db = fixtures::database().await;
    let site = db
        .add_site(&format!(
            "empty-image-{}.example.org",
            Uuid::new_v4().simple()
        ))
        .await
        .unwrap();
    let mut conn = db.pool.get().await.unwrap();
    use crate::backend::{
        crawler::{FetchFuture, Reply, SiteTransport},
        runtime::check_site,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Remote(AtomicUsize);
    impl SiteTransport for Remote {
        fn get<'a>(&'a self, url: &'a url::Url, _: usize) -> FetchFuture<'a> {
            Box::pin(async move {
                let (status, body) = match url.path() {
                    "/.well-known/nodeinfo" => {
                        let doc = serde_json::json!({"links":[{
                            "rel":"http://nodeinfo.diaspora.software/ns/schema/2.0",
                            "href":url.join("/nodeinfo/2.0").unwrap().as_str()
                        }]});
                        (200, doc.to_string().into_bytes())
                    }
                    "/nodeinfo/2.0" => (200, br#"{"version":"2.0"}"#.to_vec()),
                    "/" => match self.0.fetch_add(1, Ordering::SeqCst) {
                        0 => (200, b"<html></html>".to_vec()),
                        1 => (403, Vec::new()),
                        2 => return std::future::pending().await,
                        _ => panic!("extra homepage request"),
                    },
                    "/favicon.ico" => (404, Vec::new()),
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
    let remote = Remote(AtomicUsize::new(0));
    let mut last_due = None;
    for (iteration, owner, expected) in [
        (0, false, true),
        (1, false, false),
        (2, true, true),
        (3, false, true),
        (4, false, false),
    ] {
        if iteration == 3 {
            diesel::update(sites::table.find(site))
                .set(sites::next_image_check_at.eq(Utc::now() - Duration::minutes(1)))
                .execute(&mut conn)
                .await
                .unwrap();
        }
        let id = Uuid::new_v4();
        diesel::insert_into(jobs::table)
            .values((
                jobs::id.eq(id),
                jobs::site_id.eq(site),
                jobs::owner_requested.eq(owner),
                jobs::scheduled_at
                    .eq(Utc::now() - Duration::days(10) + Duration::seconds(iteration)),
            ))
            .execute(&mut conn)
            .await
            .unwrap();
        // Reconnect and run the embedded migrator again as on restart.
        let worker = fixtures::database().await;
        let job = worker.claim_site().await.unwrap().unwrap();
        assert_eq!(job.id, id);
        assert_eq!(
            job.needs_icon, expected,
            "empty completed collection must be remembered"
        );
        let budget = std::time::Duration::from_millis(250);
        let before = Utc::now();
        assert!(check_site(&worker, &remote, &job, budget).await.unwrap());
        assert_eq!(
            AtomicUsize::load(&remote.0, Ordering::SeqCst),
            [1, 1, 2, 3, 3][iteration as usize]
        );
        assert_eq!(
            db.public_site(&job.domain).await.unwrap().unwrap().alive,
            Some(true)
        );
        let last_error = jobs::table
            .find(id)
            .select(jobs::last_error)
            .first::<Option<String>>(&mut conn)
            .await
            .unwrap();
        assert_eq!(
            last_error.as_deref(),
            match iteration {
                2 => Some("homepage_http_status"),
                3 => Some("image_timeout"),
                _ => None,
            }
        );
        let due = sites::table
            .find(site)
            .select(sites::next_image_check_at)
            .first::<chrono::DateTime<Utc>>(&mut conn)
            .await
            .unwrap();
        if expected {
            assert!(due >= before + Duration::days(28));
            assert!(due < Utc::now() + Duration::days(32));
        } else {
            assert_eq!(Some(due), last_due);
        }
        last_due = Some(due);
    }
    assert_eq!(
        icons::table
            .find(site)
            .count()
            .get_result::<i64>(&mut conn)
            .await
            .unwrap(),
        0
    );
    diesel::delete(sites::table.find(site))
        .execute(&mut conn)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires isolated FEDKR_TEST_DATABASE_URL"]
async fn header_cache_is_independent_preserves_last_good_bytes_and_respects_visibility() {
    let db = fixtures::database().await;
    let domain = format!("separate-images-{}.example.org", Uuid::new_v4().simple());
    let site = db.add_site(&domain).await.unwrap();
    let mut conn = db.pool.get().await.unwrap();
    let favicon = b"<svg><circle cx='8' cy='8' r='8'/></svg>".to_vec();
    diesel::insert_into(icons::table)
        .values((
            icons::site_id.eq(site),
            icons::mime.eq("image/svg+xml"),
            icons::bytes.eq(&favicon),
            icons::collection_version.eq(1),
        ))
        .execute(&mut conn)
        .await
        .unwrap();
    let large = png(800, 420);
    let mut good = SiteImages::default();
    good.header = Some(Icon {
        mime: "image/png",
        bytes: large.clone(),
    });
    for (iteration, result) in [
        (0, good.clone()),
        (1, SiteImages::default()),
        (
            2,
            SiteImages {
                header: Some(Icon {
                    mime: "image/png",
                    bytes: png(16, 16),
                }),
                ..good.clone()
            },
        ),
    ] {
        store_images(&mut conn, site, &result).await.unwrap();
        assert_eq!(
            db.public_site_icon(&domain).await.unwrap().unwrap().bytes,
            favicon,
            "header never replaces the favicon"
        );
        assert_eq!(
            db.public_site_header(&domain)
                .await
                .unwrap()
                .map(|i| i.bytes),
            Some(large.clone()),
            "independent header survives failed or undersized collection #{iteration}"
        );
    }
    let new_logo = b"<svg><circle cx='8' cy='8' r='6'/></svg>".to_vec();
    let mut changed = image::DynamicImage::new_rgb8(800, 420);
    changed.as_mut_rgb8().unwrap().get_pixel_mut(4, 4).0 = [255, 0, 0];
    let mut bytes = Vec::new();
    changed
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .unwrap();
    let large = bytes;
    let refreshed = SiteImages {
        icon: Some(Icon {
            mime: "image/svg+xml",
            bytes: new_logo.clone(),
        }),
        header: Some(Icon {
            mime: "image/png",
            bytes: large.clone(),
        }),
    };
    store_images(&mut conn, site, &refreshed).await.unwrap();
    assert_eq!(
        db.public_site_icon(&domain).await.unwrap().unwrap().bytes,
        new_logo
    );
    assert_eq!(
        db.public_site_header(&domain).await.unwrap().unwrap().bytes,
        large
    );
    for (hidden, force) in [(true, false), (false, true)] {
        diesel::update(sites::table.find(site))
            .set((
                sites::is_hidden.eq(hidden),
                sites::is_force_hidden.eq(force),
            ))
            .execute(&mut conn)
            .await
            .unwrap();
        assert!(db.public_site_header(&domain).await.unwrap().is_none());
    }
    diesel::update(sites::table.find(site))
        .set((sites::is_hidden.eq(false), sites::is_force_hidden.eq(false)))
        .execute(&mut conn)
        .await
        .unwrap();
    diesel::delete(icons::table.find(site))
        .execute(&mut conn)
        .await
        .unwrap();
    assert_eq!(
        db.public_site_header(&domain).await.unwrap().unwrap().bytes,
        large,
        "header-only servers are supported"
    );
    diesel::insert_into(icons::table)
        .values((
            icons::site_id.eq(site),
            icons::mime.eq("image/png"),
            icons::bytes.eq(&large),
        ))
        .execute(&mut conn)
        .await
        .unwrap();
    assert!(
        db.public_site_header(&domain).await.unwrap().is_none(),
        "identical cached images are not duplicated"
    );
    diesel::delete(sites::table.find(site))
        .execute(&mut conn)
        .await
        .unwrap();
    assert!(db.public_site_header(&domain).await.unwrap().is_none());
}
