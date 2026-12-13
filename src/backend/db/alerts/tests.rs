use super::super::schema::{
    directory_observations as observations, directory_site_details as details,
};
use super::*;
use crate::backend::db::fixtures;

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
    assert_eq!(event_count(&db, site).await, 2);
    diesel::update(sites::table.find(site))
        .set(sites::name.eq("new name"))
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
    assert_eq!(event_count(&db, site).await, 5);

    diesel::delete(sites::table.find(site))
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
        assert_eq!(job.domain, domain);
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
    assert_eq!(prepared.domain, domain);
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
