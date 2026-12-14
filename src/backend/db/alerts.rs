//! Transactional, public-only directory events and delivery leases.
use super::schema::{
    catalog_software as sw, directory_alert_events as events, directory_alert_outbox as outbox,
    directory_sites as sites,
};
use super::Database;
use crate::backend::alerts::{Delivery, DeliveryLease, DeliveryResult};
use chrono::{DateTime, Utc};
use diesel::{
    dsl::{case_when, now},
    pg::expression::extensions::IntervalDsl,
    prelude::*,
    sql_types::{Text, Timestamptz},
};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

const NEWS: [&str; 9] = [
    "registered",
    "policy",
    "signup_open",
    "signup_closed",
    "closed",
    "reopened",
    "software_registered",
    "software_discontinued",
    "software_resumed",
];
const HEALTH: [&str; 2] = ["outage", "recovery"];
const MAX_ATTEMPTS: i32 = 4;

// Lock in event order, never skipping an earlier transition. Both inserts and
// their materialization markers share the claim transaction to preserve order.
async fn materialize_public(
    conn: &mut AsyncPgConnection,
    news: bool,
    ping: bool,
) -> diesel::QueryResult<()> {
    let mut kinds = Vec::new();
    if news {
        kinds.extend(NEWS);
    }
    if ping {
        kinds.extend(HEALTH);
    }
    let ids = events::table
        .filter(events::public_materialized_at.is_null())
        .filter(events::event_type.eq_any(kinds))
        .order((events::created_at, events::id))
        .limit(100)
        .select(events::id)
        .for_update()
        .load::<Uuid>(conn)
        .await?;
    if ids.is_empty() {
        return Ok(());
    }
    let channel =
        case_when(events::event_type.eq_any(HEALTH), "ping".into_sql::<Text>()).otherwise("news");
    let state = case_when(
        sites::is_hidden
            .nullable()
            .or(sites::is_force_hidden.nullable()),
        "skipped".into_sql::<Text>(),
    )
    .otherwise("pending");
    let rows = events::table
        .left_join(sites::table.on(sites::id.nullable().eq(events::site_id)))
        .filter(events::id.eq_any(&ids))
        .select((events::id, channel, state));
    diesel::insert_into(outbox::table)
        .values(rows)
        .into_columns((outbox::event_id, outbox::channel, outbox::state))
        .on_conflict(outbox::event_id)
        .do_nothing()
        .execute(conn)
        .await?;
    diesel::update(events::table.filter(events::id.eq_any(ids)))
        .set(events::public_materialized_at.eq(now))
        .execute(conn)
        .await?;
    Ok(())
}

#[derive(AsChangeset)]
#[diesel(table_name=outbox, treat_none_as_null=true)]
struct ReleaseLease {
    lease_token: Option<Uuid>,
    lease_until: Option<DateTime<Utc>>,
}
const RELEASE: ReleaseLease = ReleaseLease {
    lease_token: None,
    lease_until: None,
};

async fn recover_expired(conn: &mut AsyncPgConnection) -> diesel::QueryResult<()> {
    diesel::update(
        outbox::table
            .filter(outbox::state.eq("running"))
            .filter(outbox::lease_until.lt(now)),
    )
    .set((
        RELEASE,
        outbox::updated_at.eq(now),
        outbox::available_at.eq(now),
        outbox::state.eq(
            case_when(outbox::attempts.ge(MAX_ATTEMPTS), "dead".into_sql::<Text>())
                .otherwise("pending"),
        ),
        outbox::last_error.eq(case_when(
            outbox::attempts.ge(MAX_ATTEMPTS),
            "lease_expired".into_sql::<Text>().nullable(),
        )
        .otherwise(outbox::last_error)),
    ))
    .execute(conn)
    .await?;
    Ok(())
}

impl Database {
    pub(crate) async fn claim_alert_delivery(
        &self,
        news_enabled: bool,
        ping_enabled: bool,
    ) -> Result<Option<DeliveryLease>, super::StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| super::StoreError)?;
        (&mut *conn)
            .transaction::<_, diesel::result::Error, _>(async move |conn| {
                recover_expired(conn).await?;
                if news_enabled || ping_enabled {
                    materialize_public(conn, news_enabled, ping_enabled).await?;
                }
                let token = Uuid::new_v4();
                let mut channels = Vec::new();
                if news_enabled {
                    channels.push("news");
                }
                if ping_enabled {
                    channels.push("ping");
                }
                // Keep only the outbox in the locking SELECT. Events used by other
                // deliveries must not be locked or skipped with the candidate.
                let (candidate, older) = diesel::alias!(outbox as candidate, outbox as older);
                let previous = diesel::alias!(events as previous);
                let earlier = previous
                    .field(events::created_at)
                    .lt(events::created_at)
                    .or(previous
                        .field(events::created_at)
                        .eq(events::created_at)
                        .and(previous.field(events::id).lt(events::id)));
                let blocked = events::table
                    .inner_join(
                        previous.on(previous
                            .field(events::site_id)
                            .eq(events::site_id)
                            .or(previous.field(events::software_id).eq(events::software_id))),
                    )
                    .inner_join(
                        older.on(older.field(outbox::event_id).eq(previous.field(events::id))),
                    )
                    .filter(events::id.eq(candidate.field(outbox::event_id)))
                    .filter(earlier)
                    .filter(
                        older
                            .field(outbox::channel)
                            .eq(candidate.field(outbox::channel)),
                    )
                    .filter(
                        older
                            .field(outbox::state)
                            .ne_all(["sent", "skipped", "dead"]),
                    );
                let ready = candidate
                    .filter(candidate.field(outbox::state).eq("pending"))
                    .filter(candidate.field(outbox::available_at).le(now))
                    .filter(candidate.field(outbox::channel).eq_any(channels))
                    .filter(diesel::dsl::not(diesel::dsl::exists(blocked)))
                    .order(candidate.fields((outbox::created_at, outbox::id)))
                    .select(candidate.field(outbox::id))
                    .for_update()
                    .skip_locked()
                    .single_value();
                let row = diesel::update(outbox::table.filter(outbox::id.nullable().eq(ready)))
                    .set((
                        outbox::state.eq("running"),
                        outbox::attempts.eq(outbox::attempts + 1),
                        outbox::lease_token.eq(token),
                        outbox::lease_until
                            .eq((now.into_sql::<Timestamptz>() + 2.minutes()).nullable()),
                        outbox::updated_at.eq(now),
                    ))
                    .returning(outbox::id)
                    .get_result::<Uuid>(conn)
                    .await
                    .optional()?;
                Ok(row.map(|id| DeliveryLease {
                    id,
                    lease_token: token,
                }))
            })
            .await
            .map_err(|_| super::StoreError)
    }

    pub(crate) async fn prepare_alert_delivery(
        &self,
        delivery: &DeliveryLease,
    ) -> Result<Option<Delivery>, super::StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| super::StoreError)?;
        let news = outbox::channel
            .eq("news")
            .and(events::event_type.eq_any(NEWS));
        let ping = outbox::channel
            .eq("ping")
            .and(events::event_type.eq_any(HEALTH))
            .and(sites::is_closed.nullable().eq(false));
        let row = outbox::table
            .inner_join(events::table.on(events::id.eq(outbox::event_id)))
            .left_join(sites::table.on(sites::id.nullable().eq(events::site_id)))
            .left_join(sw::table.on(sw::id.nullable().eq(events::software_id)))
            .filter(outbox::id.eq(delivery.id))
            .filter(outbox::lease_token.eq(delivery.lease_token))
            .filter(outbox::state.eq("running"))
            .filter(outbox::lease_until.gt(now))
            .filter(
                sw::id.nullable().is_not_null().or(sites::is_hidden
                    .nullable()
                    .eq(false)
                    .and(sites::is_force_hidden.nullable().eq(false))),
            )
            .filter(news.or(ping))
            .select((
                outbox::channel,
                events::event_type,
                super::text_or(sites::domain.nullable(), sw::name.assume_not_null()),
                events::outage_started_at,
                events::recovered_at,
            ))
            .first::<(
                String,
                String,
                String,
                Option<DateTime<Utc>>,
                Option<DateTime<Utc>>,
            )>(&mut conn)
            .await
            .optional()?;
        if let Some((channel, event_type, subject, outage_started_at, recovered_at)) = row {
            return Ok(Some(Delivery {
                channel,
                event_type,
                subject,
                outage_started_at,
                recovered_at,
            }));
        }
        diesel::update(
            outbox::table
                .find(delivery.id)
                .filter(outbox::state.eq("running"))
                .filter(outbox::lease_token.eq(delivery.lease_token))
                .filter(outbox::lease_until.gt(now)),
        )
        .set((
            RELEASE,
            outbox::updated_at.eq(now),
            outbox::state.eq("skipped"),
        ))
        .execute(&mut conn)
        .await?;
        Ok(None)
    }

    pub(crate) async fn finish_alert_delivery(
        &self,
        delivery: &DeliveryLease,
        result: DeliveryResult,
    ) -> Result<(), super::StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| super::StoreError)?;
        let update = diesel::update(
            outbox::table
                .find(delivery.id)
                .filter(outbox::state.eq("running"))
                .filter(outbox::lease_token.eq(delivery.lease_token)),
        );
        match result {
            DeliveryResult::Sent => {
                update
                    .set((
                        RELEASE,
                        outbox::updated_at.eq(now),
                        outbox::state.eq("sent"),
                        outbox::available_at.eq(now),
                        outbox::last_error.eq(None::<String>),
                        outbox::sent_at.eq(now),
                    ))
                    .execute(&mut conn)
                    .await?
            }
            DeliveryResult::Permanent => {
                update
                    .set((
                        RELEASE,
                        outbox::updated_at.eq(now),
                        outbox::state.eq("dead"),
                        outbox::available_at.eq(now),
                        outbox::last_error.eq("permanent"),
                    ))
                    .execute(&mut conn)
                    .await?
            }
            DeliveryResult::Retryable => {
                let delay = case_when(
                    outbox::attempts.eq(1),
                    15.seconds().into_sql::<diesel::sql_types::Interval>(),
                )
                .when(outbox::attempts.eq(2), 1.minutes())
                .when(outbox::attempts.eq(3), 5.minutes())
                .otherwise(15.minutes());
                update
                    .set((
                        RELEASE,
                        outbox::updated_at.eq(now),
                        outbox::state.eq(case_when(
                            outbox::attempts.ge(MAX_ATTEMPTS),
                            "dead".into_sql::<Text>(),
                        )
                        .otherwise("pending")),
                        outbox::available_at.eq(now.into_sql::<Timestamptz>() + delay),
                        outbox::last_error.eq(case_when(
                            outbox::attempts.ge(MAX_ATTEMPTS),
                            "retry_limit".into_sql::<Text>(),
                        )
                        .otherwise("retryable")
                        .nullable()),
                    ))
                    .execute(&mut conn)
                    .await?
            }
        };
        Ok(())
    }
}

#[cfg(test)]
mod tests;
