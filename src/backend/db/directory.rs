use super::{
    schema::{
        directory_headers as headers, directory_health_checks as health, directory_icons as icons,
        directory_jobs as jobs, directory_observations as observations, directory_sites as sites,
        maintenance_schedule as schedule,
    },
    Database, StoreError,
};
use crate::backend::directory::{canonical_domain, CrawlJob, Observation, SiteImages};
use diesel::{
    dsl::{case_when, exists, not, now},
    pg::expression::extensions::IntervalDsl,
    prelude::*,
    sql_types::Text,
    sql_types::Timestamptz,
};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use super::{date_bin, gen_random_uuid, pg_try_advisory_xact_lock};

async fn take_slot(
    conn: &mut AsyncPgConnection,
    name: &str,
    slot: i64,
) -> diesel::QueryResult<bool> {
    use diesel::{query_dsl::methods::FilterDsl, upsert::excluded};
    Ok(diesel::insert_into(schedule::table)
        .values((schedule::name.eq(name), schedule::last_slot.eq(slot)))
        .on_conflict(schedule::name)
        .do_update()
        .set(schedule::last_slot.eq(excluded(schedule::last_slot)))
        .filter(schedule::last_slot.lt(excluded(schedule::last_slot)))
        .execute(conn)
        .await?
        == 1)
}

async fn cleanup_directory(conn: &mut AsyncPgConnection) -> diesel::QueryResult<()> {
    use super::schema::directory_owner_challenges as owners;
    let old = diesel::alias!(owners as expired_owners);
    let ids = old
        .filter(old.field(owners::expires_at).le(now))
        .order(old.field(owners::expires_at))
        .limit(1000)
        .select(old.field(owners::id));
    diesel::delete(owners::table.filter(owners::id.eq_any(ids)))
        .execute(conn)
        .await?;
    super::members::cleanup_expired(conn).await?;
    let cutoff = now.into_sql::<Timestamptz>() - 30.days();
    let old = diesel::alias!(health as expired_health);
    let ids = old
        .filter(old.field(health::checked_at).lt(cutoff))
        .order(old.field(health::checked_at))
        .limit(10000)
        .select(old.field(health::job_id));
    diesel::delete(health::table.filter(health::job_id.eq_any(ids)))
        .execute(conn)
        .await?;
    let old = diesel::alias!(jobs as expired_jobs);
    let ids = old
        .filter(old.field(jobs::scheduled_at).lt(cutoff))
        .filter(old.field(jobs::state).ne("running"))
        .order(old.field(jobs::scheduled_at))
        .limit(10000)
        .select(old.field(jobs::id));
    diesel::delete(jobs::table.filter(jobs::id.eq_any(ids)))
        .execute(conn)
        .await?;
    Ok(())
}

#[cfg(test)]
#[path = "directory/image_tests.rs"]
mod image_tests;

fn header_quality(mime: &str, bytes: &[u8]) -> Option<u64> {
    if bytes.len() > crate::backend::crawler::ICON_LIMIT
        || crate::backend::media::image_mime(bytes)? != mime
    {
        return None;
    }
    let (width, height) = crate::backend::media::validation::decoded_raster_dimensions(bytes)?;
    crate::backend::crawler::site_image_dimensions_suitable(width, height)
        .then_some(u64::from(width) * u64::from(height))
}

fn icon_quality(mime: &str, bytes: &[u8]) -> Option<(u8, u64)> {
    if crate::backend::media::image_mime(bytes)? != mime {
        return None;
    }
    if mime == "image/svg+xml" {
        Some((2, u64::MAX))
    } else {
        crate::backend::media::validation::decoded_raster_area(bytes).map(|area| (1, area))
    }
}

fn can_refresh_icon(new_mime: &str, new_bytes: &[u8], old_mime: &str, old_bytes: &[u8]) -> bool {
    matches!(
        (icon_quality(new_mime, new_bytes), icon_quality(old_mime, old_bytes)),
        (Some(new), Some(old)) if new >= old && new_bytes != old_bytes
    )
}

/// Registration uses the same representation as background work.
pub(super) async fn store_observation(
    conn: &mut AsyncPgConnection,
    sample: Uuid,
    site: Uuid,
    result: &Observation,
) -> Result<(), StoreError> {
    diesel::insert_into(health::table)
        .values((
            health::job_id.eq(sample),
            health::site_id.eq(site),
            health::is_alive.eq(result.alive),
            health::response_time_ms.eq(result.response_ms),
            health::status_code.eq(result.status),
            health::error.eq(&result.health_error),
            health::checked_at.eq(result.checked_at),
        ))
        .on_conflict(health::job_id)
        .do_nothing()
        .execute(conn)
        .await?;
    let values = (
        observations::is_alive.eq(result.alive),
        observations::response_time_ms.eq(result.response_ms),
        observations::status_code.eq(result.status),
        observations::health_error.eq(&result.health_error),
        observations::checked_at.eq(result.checked_at),
        observations::outage_started_at
            .eq((!result.alive).then(|| result.first_failed_at.unwrap_or(result.checked_at))),
        observations::nodeinfo_error.eq(&result.nodeinfo_error),
    );
    diesel::insert_into(observations::table)
        .values((observations::site_id.eq(site), values.clone()))
        .on_conflict(observations::site_id)
        .do_update()
        .set(values)
        .execute(conn)
        .await?;
    if let Some(n) = &result.nodeinfo {
        diesel::update(observations::table.find(site))
            .set((
                observations::software.eq(&n.software),
                observations::software_version.eq(&n.version),
                observations::observed_name.eq(&n.name),
                observations::registration_open.eq(n.registration_open),
                observations::user_count.eq(n.users),
                observations::active_user_count.eq(n.active_users),
                observations::status_count.eq(n.posts),
                observations::nodeinfo_checked_at.eq(Some(result.checked_at)),
            ))
            .execute(conn)
            .await?;
        if n.description_checked {
            // The site row is locked by the worker before its lease is checked.
            // Recheck editorial ownership and due time at publication, not just claim.
            let eligible = diesel::update(sites::table.find(site))
                .filter(sites::next_description_check_at.le(now))
                .filter(sites::description.is_null().or(sites::description.eq("")))
                .set(
                    sites::next_description_check_at.eq(now.into_sql::<Timestamptz>() + 24.hours()),
                )
                .execute(conn)
                .await?;
            if eligible == 1 {
                if let Some(description) = &n.description {
                    let value = (!description.is_empty()).then_some(description.as_str());
                    diesel::update(observations::table.find(site))
                        .filter(observations::observed_description.is_distinct_from(value))
                        .set(observations::observed_description.eq(value))
                        .execute(conn)
                        .await?;
                }
            }
        }
    }
    Ok(())
}

async fn store_images(
    conn: &mut AsyncPgConnection,
    site: Uuid,
    result: &SiteImages,
) -> Result<(), StoreError> {
    if let Some(icon) = &result.icon {
        let existing_icon = icons::table
            .find(site)
            .select((icons::mime, icons::bytes))
            .first::<(String, Vec<u8>)>(conn)
            .await
            .optional()?;
        if icon_quality(icon.mime, &icon.bytes).is_some() {
            match existing_icon {
                None => {
                    diesel::insert_into(icons::table)
                        .values((
                            icons::site_id.eq(site),
                            icons::mime.eq(icon.mime),
                            icons::bytes.eq(&icon.bytes),
                        ))
                        .on_conflict(icons::site_id)
                        .do_nothing()
                        .execute(conn)
                        .await?;
                }
                Some((old_mime, old_bytes))
                    if can_refresh_icon(icon.mime, &icon.bytes, &old_mime, &old_bytes) =>
                {
                    diesel::update(icons::table.find(site))
                        .set((
                            icons::mime.eq(icon.mime),
                            icons::bytes.eq(&icon.bytes),
                            icons::fetched_at.eq(now),
                        ))
                        .execute(conn)
                        .await?;
                }
                _ => {}
            }
        }
    }
    if let Some(header) = &result.header {
        if let Some(quality) = header_quality(header.mime, &header.bytes) {
            let existing = headers::table
                .find(site)
                .select((headers::mime, headers::bytes))
                .first::<(String, Vec<u8>)>(conn)
                .await
                .optional()?;
            let replace = existing.as_ref().is_none_or(|(mime, bytes)| {
                header.bytes != *bytes
                    && header_quality(mime, bytes).is_some_and(|old| quality >= old)
            });
            if replace {
                diesel::insert_into(headers::table)
                    .values((
                        headers::site_id.eq(site),
                        headers::mime.eq(header.mime),
                        headers::bytes.eq(&header.bytes),
                    ))
                    .on_conflict(headers::site_id)
                    .do_update()
                    .set((
                        headers::mime.eq(header.mime),
                        headers::bytes.eq(&header.bytes),
                        headers::fetched_at.eq(now),
                    ))
                    .execute(conn)
                    .await?;
            }
        }
    }
    diesel::update(sites::table.find(site))
        .set(sites::icon_collection_version.eq(2i16))
        .execute(conn)
        .await?;
    diesel::update(icons::table.find(site))
        .set(icons::collection_version.eq(2i16))
        .execute(conn)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{
        db::fixtures,
        directory::{Icon, NodeInfo},
    };
    use chrono::{Duration, Utc};

    fn valid_png() -> Vec<u8> {
        use std::io::Cursor;

        let mut bytes = Vec::new();
        image::DynamicImage::new_rgba8(32, 32)
            .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
            .unwrap();
        bytes
    }

    #[tokio::test]
    #[ignore = "requires isolated FEDKR_TEST_DATABASE_URL"]
    async fn description_refresh_is_daily_fenced_and_preserves_editorial_text() {
        let db = fixtures::database().await;
        let site = db
            .add_site(&format!("desc-{}.example.org", Uuid::new_v4().simple()))
            .await
            .unwrap();
        let mut conn = db.pool.get().await.unwrap();
        async fn manual(db: &Database, conn: &mut AsyncPgConnection, site: Uuid) -> CrawlJob {
            diesel::insert_into(jobs::table)
                .values((
                    jobs::id.eq(Uuid::new_v4()),
                    jobs::site_id.eq(site),
                    jobs::scheduled_at.eq(Utc::now()),
                    jobs::owner_requested.eq(true),
                ))
                .execute(conn)
                .await
                .unwrap();
            let job = db.claim_site().await.unwrap().unwrap();
            assert_eq!(job.site_id, site);
            job
        }
        async fn saved(
            conn: &mut AsyncPgConnection,
            site: Uuid,
        ) -> (Option<String>, chrono::DateTime<Utc>) {
            let text = observations::table
                .find(site)
                .select(observations::observed_description)
                .first(conn)
                .await
                .unwrap();
            let due = sites::table
                .find(site)
                .select(sites::next_description_check_at)
                .first(conn)
                .await
                .unwrap();
            (text, due)
        }
        let mut observation = Observation::failed("test");
        observation.nodeinfo = Some(NodeInfo {
            description_checked: true,
            description: Some("first remote description".into()),
            ..Default::default()
        });
        let first = manual(&db, &mut conn, site).await;
        assert!(first.needs_description);
        assert!(db.finish_site(&first, &observation).await.unwrap());
        let (text, due) = saved(&mut conn, site).await;
        assert_eq!(text.as_deref(), Some("first remote description"));
        assert!(due > Utc::now() + Duration::hours(23));

        // Owner requests do not bypass the daily schedule, even if a result claims a check.
        let next = manual(&db, &mut conn, site).await;
        assert!(!next.needs_description);
        observation.nodeinfo.as_mut().unwrap().description = Some("premature".into());
        assert!(db.finish_site(&next, &observation).await.unwrap());
        assert_eq!(saved(&mut conn, site).await, (text.clone(), due));

        diesel::update(sites::table.find(site))
            .set(sites::next_description_check_at.eq(Utc::now() - Duration::seconds(1)))
            .execute(&mut conn)
            .await
            .unwrap();
        let before_health_only = saved(&mut conn, site).await;
        let health_only = manual(&db, &mut conn, site).await;
        assert!(health_only.needs_description);
        observation.nodeinfo.as_mut().unwrap().description_checked = false;
        assert!(db.finish_site(&health_only, &observation).await.unwrap());
        assert_eq!(saved(&mut conn, site).await, before_health_only);
        observation.nodeinfo.as_mut().unwrap().description_checked = true;
        let failed = manual(&db, &mut conn, site).await;
        assert!(failed.needs_description);
        observation.nodeinfo.as_mut().unwrap().description = None;
        assert!(db.finish_site(&failed, &observation).await.unwrap());
        let (after_failure, failed_due) = saved(&mut conn, site).await;
        assert_eq!(after_failure, text);
        assert!(failed_due > Utc::now() + Duration::hours(23));

        diesel::update(sites::table.find(site))
            .set(sites::next_description_check_at.eq(Utc::now() - Duration::seconds(1)))
            .execute(&mut conn)
            .await
            .unwrap();
        let edited = manual(&db, &mut conn, site).await;
        assert!(edited.needs_description);
        diesel::update(sites::table.find(site))
            .set(sites::description.eq(Some("owner text")))
            .execute(&mut conn)
            .await
            .unwrap();
        observation.nodeinfo.as_mut().unwrap().description = Some("overwrite attempt".into());
        assert!(db.finish_site(&edited, &observation).await.unwrap());
        assert_eq!(saved(&mut conn, site).await.0, text);
        let owner_job = manual(&db, &mut conn, site).await;
        assert!(!owner_job.needs_description);
        assert!(db.finish_site(&owner_job, &observation).await.unwrap());

        diesel::update(sites::table.find(site))
            .set(sites::description.eq(None::<String>))
            .execute(&mut conn)
            .await
            .unwrap();
        let stale = manual(&db, &mut conn, site).await;
        diesel::update(jobs::table.find(stale.id))
            .set(jobs::lease_until.eq(Some(Utc::now() - Duration::seconds(1))))
            .execute(&mut conn)
            .await
            .unwrap();
        let current = db.claim_site().await.unwrap().unwrap();
        assert_ne!(stale.lease_token, current.lease_token);
        observation.nodeinfo.as_mut().unwrap().description = Some(String::new());
        assert!(!db.finish_site(&stale, &observation).await.unwrap());
        assert_eq!(saved(&mut conn, site).await.0, text);
        assert!(db.finish_site(&current, &observation).await.unwrap());
        assert_eq!(saved(&mut conn, site).await.0, None);
        diesel::delete(sites::table.find(site))
            .execute(&mut conn)
            .await
            .unwrap();
    }

    #[test]
    fn automatic_icon_refresh_preserves_quality() {
        use std::io::Cursor;
        fn png(width: u32, height: u32) -> Vec<u8> {
            let mut bytes = Vec::new();
            image::DynamicImage::new_rgba8(width, height)
                .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
                .unwrap();
            bytes
        }

        let large = png(512, 512);
        let small = png(32, 32);
        assert!(can_refresh_icon("image/png", &large, "image/png", &small));
        assert!(!can_refresh_icon("image/png", &small, "image/png", &large));
        assert!(!can_refresh_icon(
            "image/png",
            &small,
            "image/png",
            b"legacy"
        ));
    }

    #[tokio::test]
    #[ignore = "requires isolated FEDKR_TEST_DATABASE_URL"]
    async fn unreachable_sites_recheck_after_five_minutes_then_resume_half_hour_slots() {
        let db = fixtures::database().await;
        let site = db
            .add_site(&format!("ping-{}.example.org", Uuid::new_v4().simple()))
            .await
            .unwrap();
        let mut conn = db.pool.get().await.unwrap();
        db.enqueue_sites().await.unwrap();
        let first = db.claim_site().await.unwrap().unwrap();
        assert_eq!(first.site_id, site);
        let mut result = Observation::failed("unreachable");
        assert!(db.finish_site(&first, &result).await.unwrap());
        // Simulate a different five-minute slot without relying on wall-clock alignment.
        diesel::update(jobs::table.find(first.id))
            .set(jobs::scheduled_at.eq(Utc::now() - Duration::minutes(6)))
            .execute(&mut conn)
            .await
            .unwrap();
        for (age, expected) in [(290, 0), (301, 1), (301, 0)] {
            diesel::update(observations::table.find(site))
                .set(observations::checked_at.eq(Utc::now() - Duration::seconds(age)))
                .execute(&mut conn)
                .await
                .unwrap();
            assert_eq!(
                db.enqueue_sites().await.unwrap(),
                expected,
                "sample age {age}s"
            );
        }
        let retry = db.claim_site().await.unwrap().unwrap();
        assert_eq!(retry.site_id, site);
        result.alive = true;
        result.health_error = None;
        result.checked_at = Utc::now();
        assert!(db.finish_site(&retry, &result).await.unwrap());
        assert_eq!(db.enqueue_sites().await.unwrap(), 0);
        diesel::delete(sites::table.find(site))
            .execute(&mut conn)
            .await
            .unwrap();
    }

    #[tokio::test]
    #[ignore = "requires isolated FEDKR_TEST_DATABASE_URL"]
    async fn postgres_queue_leases_fencing_editorial_isolation_and_maintenance() {
        let db = fixtures::database().await;
        let domain = format!("crawl-{}.example.com", Uuid::new_v4().simple());
        let site = db.add_site(&domain).await.unwrap();
        let closed = db
            .add_site(&format!("closed-{}.example.com", Uuid::new_v4().simple()))
            .await
            .unwrap();
        let mut conn = db.pool.get().await.unwrap();
        diesel::update(sites::table.find(site))
            .set((
                sites::name.eq(Some("owner name")),
                sites::description.eq(Some("owner service details")),
                sites::is_hidden.eq(true),
            ))
            .execute(&mut conn)
            .await
            .unwrap();
        diesel::update(sites::table.find(closed))
            .set(sites::is_closed.eq(true))
            .execute(&mut conn)
            .await
            .unwrap();
        db.enqueue_sites().await.unwrap();
        db.enqueue_sites().await.unwrap();
        assert_eq!(
            jobs::table
                .filter(jobs::site_id.eq(site))
                .count()
                .get_result::<i64>(&mut conn)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            jobs::table
                .filter(jobs::site_id.eq(closed))
                .count()
                .get_result::<i64>(&mut conn)
                .await
                .unwrap(),
            0
        );
        let first = db.claim_site().await.unwrap().unwrap();
        assert_eq!(first.site_id, site);
        assert!(db.claim_site().await.unwrap().is_none());
        diesel::update(jobs::table.find(first.id))
            .set(jobs::lease_until.eq(Some(Utc::now() - Duration::seconds(1))))
            .execute(&mut conn)
            .await
            .unwrap();
        let recovered = db.claim_site().await.unwrap().unwrap();
        assert_eq!(first.id, recovered.id);
        assert_ne!(first.lease_token, recovered.lease_token);
        let mut result = Observation {
            alive: true,
            response_ms: Some(150),
            status: Some(200),
            health_error: None,
            checked_at: Utc::now(),
            first_failed_at: None,
            nodeinfo: Some(NodeInfo {
                name: Some("remote name".into()),
                description: Some("remote description".into()),
                users: Some(78),
                ..Default::default()
            }),
            nodeinfo_error: None,
        };
        let images = SiteImages {
            icon: Some(Icon {
                mime: "image/png",
                bytes: valid_png(),
            }),
            header: None,
        };
        assert!(!db
            .finish_site_result(&first, Ok(&result), Some(Ok(&images)))
            .await
            .unwrap());
        assert!(db
            .finish_site_result(&recovered, Ok(&result), Some(Ok(&images)))
            .await
            .unwrap());
        assert!(!db
            .finish_site_result(&recovered, Ok(&result), Some(Ok(&images)))
            .await
            .unwrap());
        assert_eq!(
            health::table
                .filter(health::site_id.eq(site))
                .count()
                .get_result::<i64>(&mut conn)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            sites::table
                .find(site)
                .select((sites::name, sites::description))
                .first::<(Option<String>, Option<String>)>(&mut conn)
                .await
                .unwrap(),
            (
                Some("owner name".into()),
                Some("owner service details".into())
            )
        );
        assert_eq!(
            observations::table
                .find(site)
                .select(observations::user_count)
                .first::<Option<i64>>(&mut conn)
                .await
                .unwrap(),
            Some(78)
        );
        diesel::update(jobs::table.find(first.id))
            .set(jobs::scheduled_at.eq(Utc::now() - Duration::hours(1)))
            .execute(&mut conn)
            .await
            .unwrap();
        db.enqueue_sites().await.unwrap();
        let next = db.claim_site().await.unwrap().unwrap();
        assert!(!next.needs_icon);
        result.nodeinfo = None;
        result.nodeinfo_error = Some("nodeinfo_http_status".into());
        assert!(db.finish_site(&next, &result).await.unwrap());
        assert_eq!(
            observations::table
                .find(site)
                .select((
                    observations::is_alive,
                    observations::user_count,
                    observations::nodeinfo_error
                ))
                .first::<(bool, Option<i64>, Option<String>)>(&mut conn)
                .await
                .unwrap(),
            (true, Some(78), Some("nodeinfo_http_status".into()))
        );
        // Seed exactly this fixture's health history; no broad database cleanup.
        diesel::delete(health::table.filter(health::site_id.eq(site)))
            .execute(&mut conn)
            .await
            .unwrap();
        for n in 1..=20 {
            diesel::insert_into(health::table)
                .values((
                    health::job_id.eq(Uuid::new_v4()),
                    health::site_id.eq(site),
                    health::is_alive.eq(true),
                    health::response_time_ms.eq(Some(n)),
                    health::checked_at.eq(Utc::now()),
                ))
                .execute(&mut conn)
                .await
                .unwrap();
        }
        diesel::update(schedule::table)
            .set(schedule::last_slot.eq(-1_i64))
            .execute(&mut conn)
            .await
            .unwrap();
        db.maintain_directory().await.unwrap();
        assert_eq!(
            observations::table
                .find(site)
                .select(observations::avg_response_time_7d)
                .first::<Option<i32>>(&mut conn)
                .await
                .unwrap(),
            Some(11)
        );
        diesel::update(health::table.filter(health::site_id.eq(site)))
            .set(health::checked_at.eq(Utc::now() - Duration::days(31)))
            .execute(&mut conn)
            .await
            .unwrap();
        diesel::update(schedule::table)
            .set(schedule::last_slot.eq(-1_i64))
            .execute(&mut conn)
            .await
            .unwrap();
        db.maintain_directory().await.unwrap();
        assert_eq!(
            observations::table
                .find(site)
                .select(observations::avg_response_time_7d)
                .first::<Option<i32>>(&mut conn)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            health::table
                .filter(health::site_id.eq(site))
                .count()
                .get_result::<i64>(&mut conn)
                .await
                .unwrap(),
            0
        );
        // A closure during HTTP collection discards the result.
        diesel::update(jobs::table.find(next.id))
            .set(jobs::scheduled_at.eq(Utc::now() - Duration::minutes(40)))
            .execute(&mut conn)
            .await
            .unwrap();
        db.enqueue_sites().await.unwrap();
        let last = db.claim_site().await.unwrap().unwrap();
        diesel::update(sites::table.find(site))
            .set(sites::is_closed.eq(true))
            .execute(&mut conn)
            .await
            .unwrap();
        assert!(!db.finish_site(&last, &result).await.unwrap());
        diesel::delete(sites::table.filter(sites::id.eq_any([site, closed])))
            .execute(&mut conn)
            .await
            .unwrap();
    }

    #[tokio::test]
    #[ignore = "requires isolated FEDKR_TEST_DATABASE_URL"]
    async fn imported_favicon_is_refreshed_by_new_image_policy() {
        async fn queue(
            db: &Database,
            site: Uuid,
            owner_requested: bool,
            schedule_offset: i32,
        ) -> Uuid {
            let id = Uuid::new_v4();
            let mut conn = db.pool.get().await.unwrap();
            diesel::insert_into(jobs::table)
                .values((
                    jobs::id.eq(id),
                    jobs::site_id.eq(site),
                    jobs::owner_requested.eq(owner_requested),
                    jobs::scheduled_at
                        .eq(now.into_sql::<Timestamptz>() - 10.years() + schedule_offset.seconds()),
                ))
                .execute(&mut conn)
                .await
                .unwrap();
            id
        }
        async fn complete(db: &Database, id: Uuid) {
            let mut conn = db.pool.get().await.unwrap();
            diesel::update(jobs::table.find(id))
                .set((
                    jobs::state.eq("complete"),
                    jobs::lease_token.eq(None::<Uuid>),
                    jobs::lease_until.eq(None::<chrono::DateTime<Utc>>),
                    jobs::completed_at.eq(Some(Utc::now())),
                ))
                .execute(&mut conn)
                .await
                .unwrap();
        }

        let db = fixtures::database().await;
        let valid_domain = format!("legacy-icon-{}.example.org", Uuid::new_v4().simple());
        let missing_domain = format!("legacy-empty-{}.example.org", Uuid::new_v4().simple());
        let absent_domain = format!("legacy-absent-{}.example.org", Uuid::new_v4().simple());
        let wrong_domain = format!("legacy-wrong-{}.example.org", Uuid::new_v4().simple());
        let valid = db.add_site(&valid_domain).await.unwrap();
        let missing = db.add_site(&missing_domain).await.unwrap();
        let absent = db.add_site(&absent_domain).await.unwrap();
        let wrong = db.add_site(&wrong_domain).await.unwrap();
        let favicon = format!("favicons/{valid_domain}.ico");
        let absent_key = format!("favicons/{absent_domain}.ico");
        let wrong_key = format!("avatars/{wrong_domain}.ico");
        let mut conn = db.pool.get().await.unwrap();
        use super::super::schema::{legacy_sites as legacy, stored_files as files};
        let rows = [
            (valid, &valid_domain, Some(&favicon)),
            (missing, &missing_domain, None),
            (absent, &absent_domain, Some(&absent_key)),
            (wrong, &wrong_domain, Some(&wrong_key)),
        ]
        .map(|(id, domain, key)| {
            (
                legacy::id.eq(id),
                legacy::domain.eq(domain),
                legacy::is_force_hidden.eq(false),
                legacy::favicon_key.eq(key),
                legacy::inserted_at.eq(now),
                legacy::updated_at.eq(now),
            )
        });
        diesel::insert_into(legacy::table)
            .values(&rows[..])
            .execute(&mut conn)
            .await
            .unwrap();
        let objects = [&favicon, &wrong_key].map(|key| {
            (
                files::object_key.eq(key),
                files::sha256.eq("a".repeat(64)),
                files::byte_count.eq(1_i64),
            )
        });
        diesel::insert_into(files::table)
            .values(&objects[..])
            .execute(&mut conn)
            .await
            .unwrap();
        drop(conn);

        let automatic = queue(&db, valid, false, 0).await;
        let job = db.claim_site().await.unwrap().unwrap();
        assert_eq!(job.site_id, valid);
        assert!(job.needs_icon);
        complete(&db, automatic).await;
        let owner = queue(&db, valid, true, 1).await;
        let job = db.claim_site().await.unwrap().unwrap();
        assert_eq!(job.site_id, valid);
        assert!(job.needs_icon);
        complete(&db, owner).await;
        for (offset, expected) in [missing, absent, wrong].into_iter().enumerate() {
            let id = queue(&db, expected, false, (offset + 2) as i32).await;
            let job = db.claim_site().await.unwrap().unwrap();
            assert_eq!(job.site_id, expected);
            assert!(job.needs_icon);
            complete(&db, id).await;
        }

        let mut conn = db.pool.get().await.unwrap();
        diesel::delete(legacy::table.filter(legacy::id.eq_any([valid, missing, absent, wrong])))
            .execute(&mut conn)
            .await
            .unwrap();
        diesel::delete(sites::table.filter(sites::id.eq_any([valid, missing, absent, wrong])))
            .execute(&mut conn)
            .await
            .unwrap();
        diesel::delete(files::table.filter(files::object_key.eq_any([favicon, wrong_key])))
            .execute(&mut conn)
            .await
            .unwrap();
    }

    #[tokio::test]
    #[ignore = "requires isolated FEDKR_TEST_DATABASE_URL"]
    async fn crawler_icon_collection_policy_refreshes_once_without_erasing_old_bytes() {
        let db = fixtures::database().await;
        let domain = format!("icon-policy-{}.example.org", Uuid::new_v4().simple());
        let site = db.add_site(&domain).await.unwrap();
        let mut conn = db.pool.get().await.unwrap();
        diesel::insert_into(icons::table)
            .values((
                icons::site_id.eq(site),
                icons::mime.eq("image/png"),
                icons::bytes.eq(b"old".to_vec()),
            ))
            .execute(&mut conn)
            .await
            .unwrap();
        db.enqueue_sites().await.unwrap();
        let first = db.claim_site().await.unwrap().unwrap();
        assert_eq!(first.site_id, site);
        assert!(first.needs_icon);
        assert!(db
            .finish_site(&first, &Observation::failed("offline"))
            .await
            .unwrap());
        assert_eq!(
            icons::table
                .find(site)
                .select((icons::bytes, icons::collection_version))
                .first::<(Vec<u8>, i16)>(&mut conn)
                .await
                .unwrap(),
            (b"old".to_vec(), 0)
        );
        let second_job = Uuid::new_v4();
        diesel::insert_into(jobs::table)
            .values((
                jobs::id.eq(second_job),
                jobs::site_id.eq(site),
                jobs::scheduled_at.eq(now.into_sql::<Timestamptz>() - 1.seconds()),
            ))
            .execute(&mut conn)
            .await
            .unwrap();
        let second = db.claim_site().await.unwrap().unwrap();
        assert_eq!(second.id, second_job);
        assert!(second.needs_icon);
        diesel::delete(sites::table.find(site))
            .execute(&mut conn)
            .await
            .unwrap();
    }
}
impl Database {
    /// Controlled-import seam, not a public registration endpoint. Existing
    /// editorial records are never overwritten by discovery or repeat import.
    pub async fn add_site(&self, domain: &str) -> Result<Uuid, StoreError> {
        let domain = canonical_domain(domain).map_err(|_| StoreError)?;
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        diesel::insert_into(sites::table)
            .values((sites::id.eq(Uuid::new_v4()), sites::domain.eq(&domain)))
            .on_conflict(sites::domain)
            .do_nothing()
            .execute(&mut conn)
            .await?;
        Ok(sites::table
            .filter(sites::domain.eq(domain))
            .select(sites::id)
            .first(&mut conn)
            .await?)
    }
    pub async fn enqueue_sites(&self) -> Result<usize, StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        // The database clock controls both the cooldown and the unique time slot.
        // A successful retry also fills its normal half-hour slot.
        let stamp = now.into_sql::<Timestamptz>();
        let denied = observations::status_code.nullable().eq_any([
            Some(401),
            Some(403),
            Some(407),
            Some(429),
            Some(451),
        ]);
        let outage = sites::health_gap_at
            .is_null()
            .and(denied.is_distinct_from(true))
            .and(observations::is_alive.nullable().eq(false))
            .and(
                observations::nodeinfo_error
                    .nullable()
                    .is_distinct_from(Some("nodeinfo_unavailable")),
            );
        let slot = case_when(
            outage.clone(),
            date_bin(
                5.minutes(),
                stamp,
                chrono::DateTime::<chrono::Utc>::UNIX_EPOCH,
            ),
        )
        .otherwise(date_bin(
            30.minutes(),
            stamp,
            chrono::DateTime::<chrono::Utc>::UNIX_EPOCH,
        ));
        let already_scheduled = jobs::table
            .filter(jobs::site_id.eq(sites::id))
            .filter(jobs::owner_requested.eq(false))
            .filter(jobs::scheduled_at.ge(slot.clone()));
        let active = jobs::table
            .filter(jobs::site_id.eq(sites::id))
            .filter(jobs::state.eq_any(["pending", "running"]));
        let due = sites::table
            .left_join(observations::table.on(observations::site_id.eq(sites::id)))
            .filter(sites::is_closed.eq(false))
            .filter(
                outage.is_distinct_from(true).or(observations::checked_at
                    .nullable()
                    .le((stamp - 5.minutes()).nullable())),
            )
            .filter(not(exists(already_scheduled)))
            .filter(not(exists(active)))
            .order(sites::id)
            .limit(1000)
            .select((gen_random_uuid(), sites::id, slot));
        Ok(diesel::insert_into(jobs::table)
            .values(due)
            .into_columns((jobs::id, jobs::site_id, jobs::scheduled_at))
            .on_conflict((jobs::site_id, jobs::scheduled_at))
            .do_nothing()
            .execute(&mut conn)
            .await?)
    }
    pub async fn claim_site(&self) -> Result<Option<CrawlJob>, StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        let token = Uuid::new_v4();
        (&mut *conn)
            .transaction(async move |conn| {
                // Reclaim expired process leases, not failed HTTP checks. A remote
                // failure is completed normally and sampled again in the next period.
                diesel::update(
                    jobs::table
                        .filter(jobs::state.eq("running"))
                        .filter(jobs::lease_until.le(now)),
                )
                .set((
                    jobs::state.eq(case_when(jobs::attempts.ge(3), "dead".into_sql::<Text>())
                        .otherwise("pending")),
                    jobs::lease_token.eq(None::<Uuid>),
                    jobs::lease_until.eq(None::<chrono::DateTime<chrono::Utc>>),
                    jobs::last_error.eq("worker_lease_expired"),
                ))
                .execute(conn)
                .await?;
                // Lock only the job, not the parent site. A concurrent owner edit must
                // neither block a claim nor make SKIP LOCKED skip a runnable job.
                let (candidate, running) = diesel::alias!(jobs as candidate, jobs as running);
                let site_id = candidate.field(jobs::site_id);
                let eligible = sites::table.filter(sites::id.eq(site_id)).filter(
                    sites::is_closed
                        .eq(false)
                        .or(candidate.field(jobs::owner_requested)),
                );
                let busy = running
                    .filter(running.field(jobs::site_id).eq(site_id))
                    .filter(running.field(jobs::state).eq("running"));
                let ready = candidate
                    .filter(candidate.field(jobs::state).eq("pending"))
                    .filter(candidate.field(jobs::attempts).lt(3))
                    .filter(candidate.field(jobs::scheduled_at).le(now))
                    .filter(exists(eligible))
                    .filter(not(exists(busy)))
                    .order(candidate.fields((jobs::scheduled_at, jobs::id)))
                    .select(candidate.field(jobs::id))
                    .for_update()
                    .skip_locked()
                    .single_value();
                // Keep site metadata and lease acquisition in one statement snapshot.
                let site = sites::table.filter(sites::id.eq(jobs::site_id));
                let domain = site.select(sites::domain).single_value().assume_not_null();
                let needs_icon = jobs::owner_requested
                    .or(exists(site.filter(sites::next_image_check_at.le(now))));
                let needs_description = exists(
                    site.filter(sites::next_description_check_at.le(now))
                        .filter(sites::description.is_null().or(sites::description.eq(""))),
                );
                let was_alive = exists(
                    observations::table
                        .filter(observations::site_id.eq(jobs::site_id))
                        .filter(observations::is_alive.or(observations::status_code.eq_any([
                            Some(401),
                            Some(403),
                            Some(407),
                            Some(429),
                            Some(451),
                        ]))),
                );
                let claim = diesel::update(jobs::table.filter(jobs::id.nullable().eq(ready)))
                    .set((
                        jobs::state.eq("running"),
                        jobs::attempts.eq(jobs::attempts + 1),
                        jobs::lease_token.eq(token),
                        jobs::lease_until
                            .eq((now.into_sql::<Timestamptz>() + 2.minutes()).nullable()),
                    ))
                    .returning((
                        jobs::id,
                        jobs::site_id,
                        domain,
                        needs_icon,
                        needs_description,
                        was_alive,
                        jobs::lease_until.assume_not_null(),
                    ))
                    .get_result::<(
                        Uuid,
                        Uuid,
                        String,
                        bool,
                        bool,
                        bool,
                        chrono::DateTime<chrono::Utc>,
                    )>(conn)
                    .await
                    .optional()?;
                Ok(claim.map(
                    |(
                        id,
                        site_id,
                        domain,
                        needs_icon,
                        needs_description,
                        was_alive,
                        lease_until,
                    )| CrawlJob {
                        id,
                        site_id,
                        domain,
                        lease_token: token,
                        needs_icon,
                        needs_description,
                        was_alive,
                        lease_until: Some(lease_until),
                    },
                ))
            })
            .await
    }
    /// Lease token and deadline fence late results from a previous worker.
    #[cfg(test)]
    pub async fn finish_site(
        &self,
        job: &CrawlJob,
        result: &Observation,
    ) -> Result<bool, StoreError> {
        self.finish_site_result(job, Ok(result), None).await
    }

    pub(crate) async fn finish_site_result(
        &self,
        job: &CrawlJob,
        result: Result<&Observation, &'static str>,
        images: Option<Result<&SiteImages, &'static str>>,
    ) -> Result<bool, StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        (&mut *conn)
            .transaction(async move |conn| {
                // Lock the parent before its job. Site deletion holds this same
                // lock while it cascades jobs, so an in-flight worker waits and
                // then sees the old UUID missing instead of deadlocking or
                // writing observations into a later same-domain registration.
                let site = sites::table
                    .find(job.site_id)
                    .for_update()
                    .select((sites::domain, sites::is_closed))
                    .first::<(String, bool)>(conn)
                    .await
                    .optional()?;
                let Some((domain, closed)) = site else {
                    return Ok(false);
                };
                let locked = jobs::table
                    .find(job.id)
                    .filter(jobs::site_id.eq(job.site_id))
                    .filter(jobs::state.eq("running"))
                    .filter(jobs::lease_token.eq(Some(job.lease_token)))
                    .filter(
                        jobs::lease_until
                            .gt(diesel::dsl::sql::<Timestamptz>("clock_timestamp()").nullable()),
                    )
                    .for_update()
                    .select(jobs::owner_requested)
                    .first::<bool>(conn)
                    .await
                    .optional()?;
                let Some(owner_requested) = locked else {
                    return Ok(false);
                };
                // Explicit owner requests may inspect a closed site once; they
                // never reopen it or enable automatic periodic collection.
                let usable = (!closed || owner_requested) && domain == job.domain;
                if usable {
                    diesel::update(sites::table.find(job.site_id))
                        .filter(
                            sites::health_gap_at
                                .is_not_null()
                                .or(result.is_err().into_sql::<diesel::sql_types::Bool>()),
                        )
                        .set(sites::health_gap_at.eq(result.is_err().then(chrono::Utc::now)))
                        .execute(conn)
                        .await?;
                    match result {
                        Ok(observation) => {
                            store_observation(conn, job.id, job.site_id, observation).await?
                        }
                        Err("nodeinfo_unavailable") => {
                            // Keep the last confirmed state for incident transitions. No
                            // sample, alert, or fabricated recovery on an observation gap.
                            diesel::update(observations::table.find(job.site_id))
                                .set(observations::nodeinfo_error.eq("nodeinfo_unavailable"))
                                .execute(conn)
                                .await?;
                        }
                        Err(_) => {}
                    }
                    if let (true, Some(attempt)) = (job.needs_icon, images) {
                        if let Ok(images) = attempt {
                            store_images(conn, job.site_id, images).await?;
                        }
                        // Even an empty, blocked or timed-out homepage consumes this
                        // refresh. Never turn a failed GET into half-hourly retries.
                        let delay = rand::Rng::gen_range(
                            &mut rand::thread_rng(),
                            28 * 24 * 60..32 * 24 * 60,
                        );
                        diesel::update(sites::table.find(job.site_id))
                            .set(
                                sites::next_image_check_at
                                    .eq(now.into_sql::<Timestamptz>() + delay.minutes()),
                            )
                            .execute(conn)
                            .await?;
                    }
                }
                diesel::update(jobs::table.find(job.id))
                    .set((
                        jobs::state.eq("complete"),
                        jobs::lease_token.eq(None::<Uuid>),
                        jobs::lease_until.eq(None::<chrono::DateTime<chrono::Utc>>),
                        jobs::completed_at.eq(Some(chrono::Utc::now())),
                        jobs::last_error.eq(if usable {
                            match result {
                                Ok(result) => result
                                    .health_error
                                    .as_deref()
                                    .or(result.nodeinfo_error.as_deref())
                                    .or_else(|| images.and_then(Result::err)),
                                Err(error) => Some(error),
                            }
                        } else {
                            Some("site_changed_or_closed")
                        }),
                    ))
                    .execute(conn)
                    .await?;
                Ok(usable)
            })
            .await
    }
    /// Hourly maintenance and six-hour trimmed averages are elected atomically.
    pub async fn maintain_directory(&self) -> Result<(), StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        (&mut *conn).transaction(async move |conn| {
            let (acquired, stamp)=diesel::select((pg_try_advisory_xact_lock(6810476213302_i64),now.into_sql::<Timestamptz>()))
                .get_result::<(bool,chrono::DateTime<chrono::Utc>)>(conn).await?;
            if !acquired {return Ok(());}
            let epoch=stamp.timestamp();
            if take_slot(conn,"cleanup",epoch.div_euclid(3600)).await? {cleanup_directory(conn).await?;}
            if take_slot(conn,"averages",(epoch-900).div_euclid(21600)).await? {
                // Same minimum 20 live samples and rounded 10% trim as Phoenix.
                // Every observation is updated, clearing stale averages as well.
                diesel::sql_query("WITH ranked AS (SELECT site_id,response_time_ms,row_number() OVER(PARTITION BY site_id ORDER BY response_time_ms) AS rank,count(*) OVER(PARTITION BY site_id) AS n FROM directory_health_checks WHERE is_alive AND response_time_ms IS NOT NULL AND checked_at>=now()-interval '7 days'), means AS (SELECT site_id,round(avg(response_time_ms))::integer AS value FROM ranked WHERE n>=20 AND rank>greatest(1,round(n*0.1)) AND rank<=n-greatest(1,round(n*0.1)) GROUP BY site_id) UPDATE directory_observations o SET avg_response_time_7d=(SELECT value FROM means WHERE means.site_id=o.site_id)").execute(conn).await?;
            }
            Ok(())
        }).await
    }
}
