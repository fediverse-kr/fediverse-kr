use super::super::schema::{
    directory_observations as observations, directory_site_details as details,
};
use super::*;
use crate::backend::db::fixtures;

use crate::backend::{
    crawler::{FetchFuture, Reply, SiteTransport},
    db::schema::{directory_health_checks as health, directory_jobs as jobs},
    runtime::check_site,
};
use std::{collections::VecDeque, sync::Mutex, time::Duration};
use url::Url;

// Local fixture only: no HTTP, DNS or publication transport.
struct Probes(Mutex<VecDeque<(u16, DateTime<Utc>)>>);
impl SiteTransport for Probes {
    fn get<'a>(&'a self, _: &'a Url, _: usize) -> FetchFuture<'a> {
        Box::pin(async { Err("homepage_blocked") })
    }
    fn probe<'a>(&'a self, url: &'a Url) -> FetchFuture<'a, (Reply, DateTime<Utc>)> {
        Box::pin(async move {
            if url.path() == "/.well-known/nodeinfo" {
                let link = serde_json::json!({"links":[{"rel":"http://nodeinfo.diaspora.software/ns/schema/2.1","href":url.join("/nodeinfo/2.1").unwrap().as_str()}]});
                return Ok((
                    Reply {
                        url: url.clone(),
                        status: 200,
                        body: Ok(link.to_string().into_bytes()),
                    },
                    Utc::now(),
                ));
            }
            assert_eq!(url.path(), "/nodeinfo/2.1");
            let (status, at) = self
                .0
                .lock()
                .unwrap()
                .pop_front()
                .expect("extra NodeInfo request");
            Ok((
                Reply {
                    url: url.clone(),
                    status,
                    body: Ok(br#"{"version":"2.1"}"#.to_vec()),
                },
                at,
            ))
        })
    }
}

async fn check(db: &Database, site: Uuid, answers: &[(u16, &str)], budget: Duration) -> Uuid {
    let id = Uuid::new_v4();
    let mut conn = db.pool.get().await.unwrap();
    diesel::insert_into(jobs::table)
        .values((
            jobs::id.eq(id),
            jobs::site_id.eq(site),
            jobs::scheduled_at.eq(now.into_sql::<Timestamptz>() - 1.hours()),
        ))
        .execute(&mut conn)
        .await
        .unwrap();
    drop(conn);
    let job = db.claim_site().await.unwrap().unwrap();
    assert_eq!(job.id, id);
    let probes = Probes(Mutex::new(
        answers
            .iter()
            .map(|(status, at)| (*status, at.parse().unwrap()))
            .collect(),
    ));
    assert!(check_site(db, &probes, &job, budget).await.unwrap());
    assert!(
        probes.0.lock().unwrap().is_empty(),
        "expected every scripted probe to run"
    );
    id
}

#[tokio::test]
#[ignore = "requires isolated FEDKR_TEST_DATABASE_URL"]
async fn confirmed_incident_times_survive_polling_and_outbox_retries() {
    let db = fixtures::database().await;
    let domain = format!("checks-{}.example.org", Uuid::new_v4().simple());
    let site = add_site(&db, &domain).await;
    let normal = Duration::from_secs(60);
    check(&db, site, &[(200, "2026-12-14T14:29:00Z")], normal).await;
    check(
        &db,
        site,
        &[(503, "2026-12-14T14:30:00Z"), (200, "2026-12-14T14:30:02Z")],
        normal,
    )
    .await;
    let timed_out = check(
        &db,
        site,
        &[(503, "2026-12-14T14:31:00Z")],
        Duration::from_millis(25),
    )
    .await;
    let deferred = check(&db, site, &[(429, "2026-12-14T14:32:00Z")], normal).await;
    let blocked = check(&db, site, &[(403, "2026-12-14T14:33:00Z")], normal).await;
    let unknown = db.public_site(&domain).await.unwrap().unwrap();
    assert_eq!(unknown.alive, None);
    assert_eq!(unknown.status(), "응답 확인 불가");
    let mut query = crate::directory::search::ServerQuery {
        query: domain.clone(),
        registration: "all".into(),
        alive: "unknown".into(),
        ..Default::default()
    };
    assert_eq!(db.search_sites(&query).await.unwrap().total, 1);
    query.alive = "yes".into();
    assert_eq!(db.search_sites(&query).await.unwrap().total, 0);
    assert!(db
        .claim_alert_delivery(false, true)
        .await
        .unwrap()
        .is_none());
    let mut conn = db.pool.get().await.unwrap();
    for (id, error) in [
        (timed_out, "collection_timeout"),
        (deferred, "upstream_backoff"),
        (blocked, "nodeinfo_unavailable"),
    ] {
        assert_eq!(
            jobs::table
                .find(id)
                .select(jobs::last_error)
                .first::<Option<String>>(&mut conn)
                .await
                .unwrap()
                .as_deref(),
            Some(error)
        );
        assert_eq!(
            health::table
                .find(id)
                .count()
                .get_result::<i64>(&mut conn)
                .await
                .unwrap(),
            0
        );
    }
    assert!(observations::table
        .find(site)
        .select(observations::is_alive)
        .first::<bool>(&mut conn)
        .await
        .unwrap());
    drop(conn);

    check(
        &db,
        site,
        &[
            (503, "2026-12-14T14:59:59Z"),
            (503, "2026-12-14T15:00:01Z"),
            (503, "2026-12-14T15:00:03Z"),
        ],
        normal,
    )
    .await;
    check(&db, site, &[(503, "2026-12-14T15:02:00Z")], normal).await;
    check(&db, site, &[(200, "2026-12-14T15:04:00Z")], normal).await;
    check(&db, site, &[(200, "2026-12-14T15:09:00Z")], normal).await;

    let first = db.claim_alert_delivery(false, true).await.unwrap().unwrap();
    let text = db
        .prepare_alert_delivery(&first)
        .await
        .unwrap()
        .unwrap()
        .message()
        .unwrap();
    assert_eq!(
        text,
        format!("🔴 {domain}에 접속할 수 없어요.\n23:59 접속 불가 확인")
    );
    db.finish_alert_delivery(&first, DeliveryResult::Retryable)
        .await
        .unwrap();
    assert!(db
        .claim_alert_delivery(false, true)
        .await
        .unwrap()
        .is_none());
    let mut conn = db.pool.get().await.unwrap();
    diesel::update(outbox::table.find(first.id))
        .set(outbox::available_at.eq(now))
        .execute(&mut conn)
        .await
        .unwrap();
    drop(conn);
    let retry = db.claim_alert_delivery(false, true).await.unwrap().unwrap();
    assert_eq!(retry.id, first.id);
    assert_ne!(retry.lease_token, first.lease_token);
    assert_eq!(
        db.prepare_alert_delivery(&retry)
            .await
            .unwrap()
            .unwrap()
            .message(),
        Some(text)
    );
    db.finish_alert_delivery(&retry, DeliveryResult::Sent)
        .await
        .unwrap();
    let recovery = db.claim_alert_delivery(false, true).await.unwrap().unwrap();
    assert_eq!(
        db.prepare_alert_delivery(&recovery)
            .await
            .unwrap()
            .unwrap()
            .message()
            .unwrap(),
        format!("🟢 {domain}에 다시 접속할 수 있어요.\n23:59 접속 불가 확인 → 00:04 복구 확인")
    );
    db.finish_alert_delivery(&recovery, DeliveryResult::Sent)
        .await
        .unwrap();
    assert!(db
        .claim_alert_delivery(false, true)
        .await
        .unwrap()
        .is_none());

    let mut conn = db.pool.get().await.unwrap();
    // A pre-migration outage has a recent poll but no trusted start.
    diesel::delete(observations::table.find(site))
        .execute(&mut conn)
        .await
        .unwrap();
    drop(conn);
    observe(&db, site, false).await;
    check(&db, site, &[(503, "2026-12-14T15:10:00Z")], normal).await;
    check(&db, site, &[(200, "2026-12-14T15:15:00Z")], normal).await;
    let legacy = db.claim_alert_delivery(false, true).await.unwrap().unwrap();
    assert_eq!(
        db.prepare_alert_delivery(&legacy)
            .await
            .unwrap()
            .unwrap()
            .message()
            .unwrap(),
        format!("🟢 {domain}에 다시 접속할 수 있어요.\n00:15 복구 확인")
    );
    diesel::delete(sites::table.find(site))
        .execute(&mut db.pool.get().await.unwrap())
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires isolated FEDKR_TEST_DATABASE_URL"]
async fn blocked_checks_are_gaps_even_before_first_success_and_after_legacy_denial() {
    let db = fixtures::database().await;
    let budget = Duration::from_secs(30);
    let at = Utc::now().to_rfc3339();
    for legacy in [true, false] {
        let domain = format!("gap-{}.example.org", Uuid::new_v4().simple());
        let site = add_site(&db, &domain).await;
        let mut conn = db.pool.get().await.unwrap();
        diesel::update(sites::table.find(site))
            .set(sites::next_image_check_at.eq(now.into_sql::<Timestamptz>() + 1.days()))
            .execute(&mut conn)
            .await
            .unwrap();
        if legacy {
            observe(&db, site, false).await;
            diesel::update(observations::table.find(site))
                .set(observations::status_code.eq(403))
                .execute(&mut conn)
                .await
                .unwrap();
            diesel::insert_into(health::table)
                .values((
                    health::site_id.eq(site),
                    health::job_id.eq(Uuid::new_v4()),
                    health::is_alive.eq(false),
                    health::checked_at.eq(now),
                    health::status_code.eq(403),
                ))
                .execute(&mut conn)
                .await
                .unwrap();
        }
        drop(conn);
        let prior = event_count(&db, site).await;
        for status in [403, 200, 403, 200] {
            check(&db, site, &[(status, &at)], budget).await;
            let found = db.public_site(&domain).await.unwrap().unwrap();
            assert_eq!(
                found.status(),
                if status == 200 {
                    "최근 응답 확인"
                } else {
                    "응답 확인 불가"
                }
            );
            assert_eq!(event_count(&db, site).await, prior, "no false recovery");
        }
        let history = db.public_health_history(&domain).await.unwrap().unwrap();
        assert_eq!(history.checks.len(), 2);
        assert!(history.checks.iter().all(|h| h.alive));
        diesel::delete(sites::table.find(site))
            .execute(&mut db.pool.get().await.unwrap())
            .await
            .unwrap();
    }
}

async fn add_site(db: &Database, domain: &str) -> Uuid {
    let id = Uuid::new_v4();
    let mut conn = db.pool.get().await.unwrap();
    diesel::insert_into(sites::table)
        .values((sites::id.eq(id), sites::domain.eq(domain)))
        .execute(&mut conn)
        .await
        .unwrap();
    id
}

async fn event_count(db: &Database, site: Uuid) -> i64 {
    let mut conn = db.pool.get().await.unwrap();
    events::table
        .filter(events::site_id.eq(site))
        .count()
        .get_result(&mut conn)
        .await
        .unwrap()
}

async fn observe(db: &Database, site: Uuid, alive: bool) {
    let mut conn = db.pool.get().await.unwrap();
    diesel::insert_into(observations::table)
        .values((
            observations::site_id.eq(site),
            observations::is_alive.eq(alive),
            observations::checked_at.eq(now),
        ))
        .on_conflict(observations::site_id)
        .do_update()
        .set((
            observations::is_alive.eq(alive),
            observations::checked_at.eq(now),
        ))
        .execute(&mut conn)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires isolated FEDKR_TEST_DATABASE_URL"]
async fn directory_triggers_capture_registration_material_changes_and_health_transitions_only() {
    let db = fixtures::database().await;
    let marker = Uuid::new_v4().simple().to_string();
    let domain = format!("alerts-{marker}.example.org");
    let site = add_site(&db, &domain).await;
    assert_eq!(event_count(&db, site).await, 1);

    let mut conn = db.pool.get().await.unwrap();
    diesel::insert_into(details::table)
        .values((details::site_id.eq(site), details::rules.eq("be kind")))
        .execute(&mut conn)
        .await
        .unwrap();
    assert_eq!(event_count(&db, site).await, 1);
    diesel::update(sites::table.find(site))
        .set(sites::name.eq("new name"))
        .execute(&mut conn)
        .await
        .unwrap();
    assert_eq!(event_count(&db, site).await, 1);
    diesel::update(details::table.find(site))
        .set((
            details::invite_only.eq(true),
            details::approval_required.eq(true),
        ))
        .execute(&mut conn)
        .await
        .unwrap();
    assert_eq!(event_count(&db, site).await, 2);
    diesel::update(details::table.find(site))
        .set(details::invite_only.eq(false))
        .execute(&mut conn)
        .await
        .unwrap();
    assert_eq!(event_count(&db, site).await, 3);

    observe(&db, site, true).await;
    assert_eq!(event_count(&db, site).await, 3);
    diesel::update(observations::table.find(site))
        .set(observations::user_count.eq(99_i64))
        .execute(&mut conn)
        .await
        .unwrap();
    assert_eq!(event_count(&db, site).await, 3);
    diesel::update(observations::table.find(site))
        .set(observations::is_alive.eq(false))
        .execute(&mut conn)
        .await
        .unwrap();
    assert_eq!(event_count(&db, site).await, 4);

    diesel::update(sites::table.find(site))
        .set((sites::is_hidden.eq(true), sites::name.eq("hidden name")))
        .execute(&mut conn)
        .await
        .unwrap();
    assert_eq!(event_count(&db, site).await, 4);
    diesel::update(sites::table.find(site))
        .set((sites::is_hidden.eq(false), sites::name.eq("visible again")))
        .execute(&mut conn)
        .await
        .unwrap();
    assert_eq!(event_count(&db, site).await, 4);
    for closed in [true, true, false] {
        diesel::update(sites::table.find(site))
            .set(sites::is_closed.eq(closed))
            .execute(&mut conn)
            .await
            .unwrap();
    }
    for open in [Some(true), Some(false), None, Some(false), Some(true)] {
        diesel::update(observations::table.find(site))
            .set(observations::registration_open.eq(open))
            .execute(&mut conn)
            .await
            .unwrap();
    }
    let kinds = events::table
        .filter(events::site_id.eq(site))
        .order(events::created_at)
        .select(events::event_type)
        .load::<String>(&mut conn)
        .await
        .unwrap();
    assert_eq!(
        kinds,
        [
            "registered",
            "policy",
            "policy",
            "outage",
            "closed",
            "reopened",
            "signup_closed",
            "signup_open"
        ]
    );

    diesel::delete(sites::table.find(site))
        .execute(&mut conn)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires isolated FEDKR_TEST_DATABASE_URL"]
async fn software_news_tracks_confirmed_transitions_not_edits() {
    use super::super::schema::{catalog_software as sw, catalog_software_state as state};
    let db = fixtures::database().await;
    let mut conn = db.pool.get().await.unwrap();
    let name = format!("app-{}", Uuid::new_v4().simple());
    let id = -971405_i64;
    diesel::insert_into(sw::table)
        .values((
            sw::id.eq(id),
            sw::name.eq(&name),
            sw::display_name.eq("not @a-mention"),
            sw::is_featured.eq(false),
            sw::display_order.eq(0),
            sw::inserted_at.eq(now),
            sw::updated_at.eq(now),
        ))
        .execute(&mut conn)
        .await
        .unwrap();
    diesel::update(sw::table.find(id))
        .set(sw::description.eq("edit"))
        .execute(&mut conn)
        .await
        .unwrap();
    diesel::insert_into(state::table)
        .values(state::software_id.eq(id))
        .execute(&mut conn)
        .await
        .unwrap();
    let first = db.claim_alert_delivery(true, false).await.unwrap().unwrap();
    let news = db.prepare_alert_delivery(&first).await.unwrap().unwrap();
    assert_eq!(news.channel, "news");
    assert_eq!(
        news.message().unwrap(),
        format!("새 소프트웨어가 등록됐어요: {name}")
    );
    for status in [
        Some("discontinued"),
        Some("discontinued"),
        Some("uncertain"),
        None,
        Some("renamed"),
        Some("discontinued"),
        Some("resumed"),
        Some("resumed"),
    ] {
        diesel::update(state::table.find(id))
            .set(state::development_status.eq(status))
            .execute(&mut conn)
            .await
            .unwrap();
    }
    assert!(db
        .claim_alert_delivery(true, false)
        .await
        .unwrap()
        .is_none());
    db.finish_alert_delivery(&first, DeliveryResult::Sent)
        .await
        .unwrap();
    for text in ["개발 중단", "개발 중단", "개발 재개"] {
        let lease = db.claim_alert_delivery(true, false).await.unwrap().unwrap();
        let item = db.prepare_alert_delivery(&lease).await.unwrap().unwrap();
        assert_eq!(
            item.message().unwrap(),
            format!("소프트웨어 {text}: {name}")
        );
        db.finish_alert_delivery(&lease, DeliveryResult::Sent)
            .await
            .unwrap();
    }
    assert!(db
        .claim_alert_delivery(true, false)
        .await
        .unwrap()
        .is_none());
    diesel::delete(sw::table.find(id))
        .execute(&mut conn)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires isolated FEDKR_TEST_DATABASE_URL"]
async fn public_ping_reports_only_transitions() {
    let db = fixtures::database().await;
    let domain = format!("ping-{}.example.org", Uuid::new_v4().simple());
    let site = add_site(&db, &domain).await;
    for alive in [true, false, false, true, true] {
        observe(&db, site, alive).await;
    }
    for expected in ["outage", "recovery"] {
        let lease = db.claim_alert_delivery(false, true).await.unwrap().unwrap();
        let job = db.prepare_alert_delivery(&lease).await.unwrap().unwrap();
        assert_eq!(job.subject, domain);
        assert_eq!(job.channel, "ping");
        assert_eq!(job.event_type, expected);
        // Recovery cannot pass an outage that is still being delivered.
        if expected == "outage" {
            assert!(db
                .claim_alert_delivery(false, true)
                .await
                .unwrap()
                .is_none());
        }
        db.finish_alert_delivery(&lease, DeliveryResult::Sent)
            .await
            .unwrap();
    }
    assert!(db
        .claim_alert_delivery(false, true)
        .await
        .unwrap()
        .is_none());
    observe(&db, site, false).await;
    let pending = db.claim_alert_delivery(false, true).await.unwrap().unwrap();
    let mut conn = db.pool.get().await.unwrap();
    diesel::update(sites::table.find(site))
        .set(sites::is_hidden.eq(true))
        .execute(&mut conn)
        .await
        .unwrap();
    assert!(db.prepare_alert_delivery(&pending).await.unwrap().is_none());
    diesel::delete(sites::table.find(site))
        .execute(&mut conn)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires isolated FEDKR_TEST_DATABASE_URL"]
async fn alert_leases_prevent_duplicate_claims_and_completed_work_is_not_reclaimed() {
    let db = fixtures::database().await;
    let marker = Uuid::new_v4().simple().to_string();
    let domain = format!("lease-{marker}.example.org");
    let site = add_site(&db, &domain).await;
    observe(&db, site, true).await;
    observe(&db, site, false).await;

    let (left, right) = tokio::join!(
        db.claim_alert_delivery(true, false),
        db.claim_alert_delivery(true, false),
    );
    let first = left
        .unwrap()
        .xor(right.unwrap())
        .expect("exactly one claimant");
    let prepared = db.prepare_alert_delivery(&first).await.unwrap().unwrap();
    assert_eq!(prepared.channel, "news");
    assert_eq!(prepared.event_type, "registered");
    assert_eq!(prepared.subject, domain);
    db.finish_alert_delivery(&first, DeliveryResult::Retryable)
        .await
        .unwrap();
    let mut conn = db.pool.get().await.unwrap();
    let (at, updated) = outbox::table
        .find(first.id)
        .select((outbox::available_at, outbox::updated_at))
        .first::<(DateTime<Utc>, DateTime<Utc>)>(&mut conn)
        .await
        .unwrap();
    assert_eq!(at - updated, chrono::Duration::seconds(15));
    diesel::update(outbox::table.find(first.id))
        .set(outbox::available_at.eq(now))
        .execute(&mut conn)
        .await
        .unwrap();
    let next = db.claim_alert_delivery(true, false).await.unwrap().unwrap();
    assert_eq!(first.id, next.id);
    assert_ne!(first.lease_token, next.lease_token);
    db.finish_alert_delivery(&first, DeliveryResult::Permanent)
        .await
        .unwrap();
    assert!(db.prepare_alert_delivery(&next).await.unwrap().is_some());
    db.finish_alert_delivery(&next, DeliveryResult::Sent)
        .await
        .unwrap();
    assert!(db
        .claim_alert_delivery(true, false)
        .await
        .unwrap()
        .is_none());

    diesel::delete(sites::table.find(site))
        .execute(&mut conn)
        .await
        .unwrap();
}
