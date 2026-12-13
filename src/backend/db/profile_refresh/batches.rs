//! Administrator requests are durable authority records, never fake user sessions.
use super::{ensure_media, row, Database};
use crate::backend::db::{
    pg_advisory_xact_lock,
    schema::{
        member_admin_roles as roles, member_legacy_claims as claims,
        member_linked_accounts as accounts, member_profile_media as media, member_users as users,
        profile_refresh_batches as batches, profile_refresh_jobs as jobs,
    },
};
use crate::backend::{
    auth::AuthenticatedSession,
    profile_refresh::{Authority, BatchJob, Error, Ticket},
};
use crate::{
    backend::{db::moderation, moderation::Error as AdminError},
    moderation::ProfileBatch,
};
use chrono::{DateTime, Utc};
use diesel::{
    dsl::{exists, now},
    pg::expression::extensions::IntervalDsl,
    prelude::*,
    sql_types::{Timestamptz, Uuid as SqlUuid},
};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

async fn gate(conn: &mut AsyncPgConnection) -> diesel::QueryResult<()> {
    diesel::select(pg_advisory_xact_lock(6810476213314_i64))
        .execute(conn)
        .await
        .map(|_| ())
}

async fn summary(conn: &mut AsyncPgConnection, id: Uuid) -> Result<ProfileBatch, AdminError> {
    // One snapshot, at most one aggregate row per job state, even for large batches.
    let rows = batches::table
        .left_join(jobs::table.on(jobs::batch_id.eq(batches::id)))
        .filter(batches::id.eq(id))
        .group_by((batches::state, jobs::state))
        .select((
            batches::state,
            jobs::state.nullable(),
            diesel::dsl::count(jobs::member_id.nullable()),
        ))
        .load::<(String, Option<String>, i64)>(conn)
        .await?;
    let Some((state, _, _)) = rows.as_slice().first() else {
        return Err(diesel::result::Error::NotFound.into());
    };
    let mut result = ProfileBatch {
        id: id.to_string(),
        state: state.clone(),
        total: 0,
        pending: 0,
        running: 0,
        succeeded: 0,
        partial: 0,
        failed: 0,
        skipped: 0,
        cancelled: 0,
    };
    for (_, state, count) in rows {
        let Some(state) = state else { continue };
        result.total += count;
        match state.as_str() {
            "pending" => result.pending += count,
            "running" => result.running += count,
            "succeeded" => result.succeeded += count,
            "partial" => result.partial += count,
            "failed" => result.failed += count,
            "skipped" => result.skipped += count,
            "cancelled" => result.cancelled += count,
            _ => {}
        }
    }
    Ok(result)
}

impl Database {
    pub async fn profile_batch_status(
        &self,
        s: &AuthenticatedSession,
    ) -> Result<Option<ProfileBatch>, AdminError> {
        let mut conn = self.pool.get().await.map_err(|_| AdminError::Unavailable)?;
        (&mut *conn)
            .transaction(async |conn| {
                moderation::authorize(conn, s, false).await?;
                let last = batches::table
                    .order((batches::created_at.desc(), batches::id.desc()))
                    .select(batches::id)
                    .first::<Uuid>(conn)
                    .await
                    .optional()?;
                match last {
                    Some(id) => summary(conn, id).await.map(Some),
                    None => Ok(None),
                }
            })
            .await
    }

    pub async fn start_profile_batch(
        &self,
        s: &AuthenticatedSession,
    ) -> Result<ProfileBatch, AdminError> {
        let mut conn = self.pool.get().await.map_err(|_| AdminError::Unavailable)?;
        (&mut *conn)
            .transaction(async |conn| {
                gate(conn).await?;
                moderation::authorize(conn, s, true).await?;
                if let Some(current) = batches::table
                    .filter(batches::state.eq("running"))
                    .select(batches::id)
                    .first::<Uuid>(conn)
                    .await
                    .optional()?
                {
                    return summary(conn, current).await;
                }
                let id = Uuid::new_v4();
                diesel::insert_into(batches::table)
                    .values((
                        batches::id.eq(id),
                        batches::actor_id.eq(Some(s.member.id)),
                        batches::state.eq("running"),
                    ))
                    .execute(conn)
                    .await?;
                // A fixed set: new signups during this batch are not silently added.
                let targets = users::table.select((id.into_sql::<SqlUuid>(), users::id));
                let count = diesel::insert_into(jobs::table)
                    .values(targets)
                    .into_columns((jobs::batch_id, jobs::member_id))
                    .execute(conn)
                    .await?;
                if count == 0 {
                    diesel::update(batches::table.filter(batches::id.eq(id)))
                        .set((
                            batches::state.eq("complete"),
                            batches::finished_at.eq(now.into_sql::<Timestamptz>().nullable()),
                        ))
                        .execute(conn)
                        .await?;
                }
                summary(conn, id).await
            })
            .await
    }

    pub async fn cancel_profile_batch(
        &self,
        s: &AuthenticatedSession,
        id: Uuid,
    ) -> Result<ProfileBatch, AdminError> {
        let mut conn = self.pool.get().await.map_err(|_| AdminError::Unavailable)?;
        (&mut *conn)
            .transaction(async |conn| {
                gate(conn).await?;
                moderation::authorize(conn, s, false).await?;
                cancel(conn, id).await?;
                summary(conn, id).await
            })
            .await
    }

    pub(crate) async fn claim_profile_job(&self) -> Result<Option<BatchJob>, Error> {
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async |conn| {
                gate(conn).await.map_err(|_| Error::Unavailable)?;
                // Revoked/deleted/banned initiators cannot keep changing other users.
                let initiator = users::table
                    .inner_join(roles::table.on(roles::member_id.eq(users::id)))
                    .filter(users::id.nullable().eq(batches::actor_id))
                    .filter(users::is_banned.eq(false));
                let batches_to_cancel = batches::table
                    .filter(batches::state.eq("running"))
                    .filter(diesel::dsl::not(exists(initiator)))
                    .select(batches::id)
                    .load::<Uuid>(conn)
                    .await?;
                for id in batches_to_cancel {
                    cancel(conn, id).await.map_err(|_| Error::Unavailable)?;
                }
                let running_batches = batches::table
                    .filter(batches::state.eq("running"))
                    .select(batches::id);
                diesel::update(
                    jobs::table
                        .filter(jobs::batch_id.eq_any(running_batches))
                        .filter(jobs::state.eq("running"))
                        .filter(jobs::lease_until.lt(now))
                        .filter(jobs::attempts.ge(3)),
                )
                .set((
                    jobs::state.eq("failed"),
                    jobs::lease_token.eq(None::<Uuid>),
                    jobs::lease_until.eq(None::<DateTime<Utc>>),
                ))
                .execute(conn)
                .await?;
                finish_batches(conn).await?;
                let running_batches = batches::table
                    .filter(batches::state.eq("running"))
                    .select(batches::id);
                let candidate = jobs::table
                    .filter(jobs::batch_id.eq_any(running_batches))
                    .filter(
                        jobs::state
                            .eq("pending")
                            .or(jobs::state.eq("running").and(jobs::lease_until.lt(now))),
                    )
                    .filter(jobs::attempts.lt(3))
                    .order(jobs::member_id)
                    .limit(1)
                    .for_update()
                    .select((jobs::batch_id, jobs::member_id))
                    .first::<(Uuid, Uuid)>(conn)
                    .await
                    .optional()?;
                let Some((batch, member)) = candidate else {
                    return Ok(None);
                };
                let job = BatchJob {
                    batch,
                    member,
                    lease: Uuid::new_v4(),
                };
                diesel::update(
                    jobs::table
                        .filter(jobs::batch_id.eq(job.batch))
                        .filter(jobs::member_id.eq(job.member)),
                )
                .set((
                    jobs::state.eq("running"),
                    jobs::attempts.eq(jobs::attempts + 1),
                    jobs::lease_token.eq(Some(job.lease)),
                    jobs::lease_until.eq((now.into_sql::<Timestamptz>() + 3.minutes()).nullable()),
                ))
                .execute(conn)
                .await?;
                Ok(Some(job))
            })
            .await
    }

    pub(crate) async fn complete_profile_job(
        &self,
        job: &BatchJob,
        outcome: &str,
    ) -> Result<(), Error> {
        if !["succeeded", "partial", "failed", "skipped"].contains(&outcome) {
            return Err(Error::Unavailable);
        }
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async |conn| {
                gate(conn).await.map_err(|_| Error::Unavailable)?;
                diesel::update(
                    jobs::table
                        .filter(jobs::batch_id.eq(job.batch))
                        .filter(jobs::member_id.eq(job.member))
                        .filter(jobs::lease_token.eq(Some(job.lease)))
                        .filter(jobs::state.eq("running"))
                        .filter(jobs::lease_until.gt(now)),
                )
                .set((
                    jobs::state.eq(outcome),
                    jobs::lease_token.eq(None::<Uuid>),
                    jobs::lease_until.eq(None::<DateTime<Utc>>),
                ))
                .execute(conn)
                .await?;
                finish_batches(conn).await
            })
            .await
    }

    pub(crate) async fn begin_batch_profile(
        &self,
        job: &BatchJob,
    ) -> Result<Option<Ticket>, Error> {
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async |conn| {
                authorize_job(conn, job).await?;
                let Some(source) = source(conn, job.member).await? else {
                    return Ok(None);
                };
                ensure_media(conn, job.member, source.account).await?;
                if row(conn, job.member).await?.cooling {
                    return Err(Error::Busy);
                }
                let request = Uuid::new_v4();
                diesel::update(media::table.filter(media::member_id.eq(job.member)))
                    .set((
                        media::request_id.eq(Some(request)),
                        media::requested_at
                            .eq(now.into_sql::<diesel::sql_types::Timestamptz>().nullable()),
                        media::refresh_failed.eq(false),
                    ))
                    .execute(conn)
                    .await?;
                Ok(Some(Ticket {
                    authority: Authority::Batch(job.clone()),
                    member: job.member,
                    account: source.account,
                    actor_id: source.actor_id,
                    handle: source.handle,
                    request,
                }))
            })
            .await
    }
}

async fn cancel(conn: &mut AsyncPgConnection, id: Uuid) -> Result<(), AdminError> {
    diesel::update(
        batches::table
            .filter(batches::id.eq(id))
            .filter(batches::state.eq("running")),
    )
    .set((
        batches::state.eq("cancelled"),
        batches::finished_at.eq(now.into_sql::<Timestamptz>().nullable()),
    ))
    .execute(conn)
    .await?;
    diesel::update(
        jobs::table
            .filter(jobs::batch_id.eq(id))
            .filter(jobs::state.eq_any(["pending", "running"])),
    )
    .set((
        jobs::state.eq("cancelled"),
        jobs::lease_token.eq(None::<Uuid>),
        jobs::lease_until.eq(None::<DateTime<Utc>>),
    ))
    .execute(conn)
    .await?;
    Ok(())
}

async fn finish_batches(conn: &mut AsyncPgConnection) -> Result<(), Error> {
    let unfinished = jobs::table
        .filter(jobs::batch_id.eq(batches::id))
        .filter(jobs::state.eq_any(["pending", "running"]));
    diesel::update(
        batches::table
            .filter(batches::state.eq("running"))
            .filter(diesel::dsl::not(exists(unfinished))),
    )
    .set((
        batches::state.eq("complete"),
        batches::finished_at.eq(now.into_sql::<Timestamptz>().nullable()),
    ))
    .execute(conn)
    .await?;
    Ok(())
}

pub(super) async fn authorize_job(
    conn: &mut AsyncPgConnection,
    job: &BatchJob,
) -> Result<(), Error> {
    gate(conn).await.map_err(|_| Error::Unavailable)?;
    // Match the batch/lease before locking the target. Role changes take the same gate.
    let active = batches::table
        .inner_join(jobs::table.on(jobs::batch_id.eq(batches::id)))
        .filter(batches::actor_id.eq(users::id.nullable()))
        .filter(batches::id.eq(job.batch))
        .filter(batches::state.eq("running"))
        .filter(jobs::member_id.eq(job.member))
        .filter(jobs::state.eq("running"))
        .filter(jobs::lease_token.eq(job.lease))
        .filter(jobs::lease_until.gt(now));
    let allowed = users::table
        .filter(users::is_banned.eq(false))
        .filter(exists(roles::table.filter(roles::member_id.eq(users::id))))
        .filter(exists(active))
        .select(users::id)
        .for_no_key_update()
        .first::<Uuid>(conn)
        .await
        .optional()?
        .is_some();
    if !allowed {
        return Err(Error::Superseded);
    }
    // No synthetic session is made for the target member.
    let available = users::table
        .find(job.member)
        .for_no_key_update()
        .select(users::is_banned)
        .first::<bool>(conn)
        .await
        .optional()?
        .is_some_and(|banned| !banned);
    if !available {
        return Err(Error::Superseded);
    }
    Ok(())
}

pub(super) struct Source {
    pub account: Option<Uuid>,
    pub actor_id: Option<String>,
    pub handle: String,
}

#[derive(Queryable)]
struct LinkedSource {
    account: Uuid,
    actor_id: String,
    handle: String,
}

pub(super) async fn source(
    conn: &mut AsyncPgConnection,
    member: Uuid,
) -> Result<Option<Source>, Error> {
    // A chosen source wins. Never choose a different identity after unlinking.
    let other = diesel::alias!(accounts as other_account);
    let multiple = other
        .filter(other.field(accounts::member_id).eq(accounts::member_id))
        .filter(other.field(accounts::id).ne(accounts::id));
    if let Some(source) = accounts::table
        .left_join(media::table.on(media::member_id.eq(accounts::member_id)))
        .filter(accounts::member_id.eq(member))
        .filter(
            media::source_account_id
                .nullable()
                .eq(accounts::id.nullable())
                .or(media::member_id
                    .nullable()
                    .is_null()
                    .and(diesel::dsl::not(exists(multiple)))),
        )
        .select((accounts::id, accounts::actor_url, accounts::handle))
        .first::<LinkedSource>(conn)
        .await
        .optional()?
    {
        return Ok(Some(Source {
            account: Some(source.account),
            actor_id: Some(source.actor_id),
            handle: source.handle,
        }));
    }
    // Unclaimed Phoenix members still have their original address. Resolving
    // media must NOT pin the actor, attach an account, or grant login rights.
    let handle = claims::table
        .filter(claims::member_id.eq(member))
        .filter(claims::actor_url.is_null())
        .filter(diesel::dsl::not(exists(
            accounts::table.filter(accounts::member_id.eq(claims::member_id)),
        )))
        .select(claims::handle)
        .first::<String>(conn)
        .await
        .optional()?;
    Ok(handle.map(|handle| Source {
        account: None,
        actor_id: None,
        handle,
    }))
}
