//! Persistence for direct-message challenges. The code digest is checked under
//! row lock; successful claims are bridged into the existing API-login row and
//! transaction so member attachment and session issuance stay atomic.
use super::{Database, StoreError};
use crate::backend::{
    api_login::{self, Pending},
    auth::{self, AuthenticatedSession},
    federation::{transport::safe_url, ResolvedActor},
    flow::{self, FlowError},
};
use chrono::{DateTime, Utc};
use diesel::{dsl::now as sql_now, prelude::*};
use diesel_async::{AsyncConnection, RunQueryDsl};
use subtle::ConstantTimeEq;
use uuid::Uuid;

diesel::table! {
    member_dm_logins (id) {
        id -> Uuid,
        actor_url -> Text,
        handle -> Text,
        display_name -> Text,
        profile_url -> Text,
        outbox_url -> Text,
        actor_published_at -> Nullable<Timestamptz>,
        member_id -> Nullable<Uuid>,
        session_id -> Nullable<Uuid>,
        browser_hash -> Bytea,
        code_hash -> Bytea,
        attempts -> Int4,
        created_at -> Timestamptz,
        expires_at -> Timestamptz,
        claimed_at -> Nullable<Timestamptz>,
        consumed_at -> Nullable<Timestamptz>,
    }
}
use member_dm_logins as flows;

use super::api_login::member_api_logins as dm_api_logins;

const MAX_ATTEMPTS: i32 = 5;

#[derive(Queryable, Selectable)]
#[diesel(table_name = member_dm_logins)]
struct Record {
    id: Uuid,
    actor_url: String,
    handle: String,
    display_name: String,
    profile_url: String,
    outbox_url: String,
    actor_published_at: Option<DateTime<Utc>>,
    member_id: Option<Uuid>,
    session_id: Option<Uuid>,
    browser_hash: Vec<u8>,
    code_hash: Vec<u8>,
    attempts: i32,
    created_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    claimed_at: Option<DateTime<Utc>>,
    consumed_at: Option<DateTime<Utc>>,
}

pub(crate) struct Claimed {
    pub(crate) pending: Pending,
    pub(crate) actor: ResolvedActor,
}

fn same_hash(left: &[u8], right: &[u8]) -> bool {
    left.len() == 32 && right.len() == 32 && bool::from(left.ct_eq(right))
}

fn actor(row: &Record) -> ResolvedActor {
    ResolvedActor {
        id: row.actor_url.clone(),
        handle: row.handle.clone(),
        name: Some(row.display_name.clone()),
        published: row.actor_published_at,
        outbox: row.outbox_url.clone(),
        profile_url: Some(row.profile_url.clone()),
        media: Default::default(),
    }
}

impl Database {
    pub(crate) async fn create_dm_login(
        &self,
        id: Uuid,
        actor: &ResolvedActor,
        browser_hash: &[u8],
        code_hash: &[u8],
        created_at: DateTime<Utc>,
        expires_at: DateTime<Utc>,
        session: Option<&AuthenticatedSession>,
    ) -> Result<(), StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        let expired = flows::table
            .select(flows::id)
            .filter(flows::expires_at.le(sql_now))
            .limit(256)
            .load::<Uuid>(&mut conn)
            .await?;
        if !expired.is_empty() {
            diesel::delete(flows::table.filter(flows::id.eq_any(expired)))
                .execute(&mut conn)
                .await?;
        }
        let expired_api = dm_api_logins::table
            .select(dm_api_logins::id)
            .filter(dm_api_logins::provider.eq("dm"))
            .filter(dm_api_logins::expires_at.le(sql_now))
            .limit(256)
            .load::<Uuid>(&mut conn)
            .await?;
        if !expired_api.is_empty() {
            diesel::delete(dm_api_logins::table.filter(dm_api_logins::id.eq_any(expired_api)))
                .execute(&mut conn)
                .await?;
        }
        diesel::insert_into(flows::table)
            .values((
                flows::id.eq(id),
                flows::actor_url.eq(&actor.id),
                flows::handle.eq(&actor.handle),
                flows::display_name.eq(flow::display_name(actor)),
                flows::profile_url.eq(actor.profile_url.as_deref().unwrap_or(&actor.id)),
                flows::outbox_url.eq(&actor.outbox),
                flows::actor_published_at.eq(actor.published),
                flows::member_id.eq(session.map(|value| value.member.id)),
                flows::session_id.eq(session.map(|value| value.id)),
                flows::browser_hash.eq(browser_hash),
                flows::code_hash.eq(code_hash),
                flows::created_at.eq(created_at),
                flows::expires_at.eq(expires_at),
            ))
            .execute(&mut conn)
            .await?;
        Ok(())
    }

    pub(crate) async fn cancel_dm_login(&self, id: Uuid) -> Result<(), StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        diesel::delete(flows::table.find(id))
            .execute(&mut conn)
            .await?;
        Ok(())
    }

    pub(crate) async fn claim_dm_login(
        &self,
        id: Uuid,
        nonce: &str,
        code_hash: &[u8],
        session: Option<&AuthenticatedSession>,
    ) -> Result<Claimed, FlowError> {
        let mut conn = self.pool.get().await.map_err(|_| FlowError::Unavailable)?;
        (&mut *conn)
            .transaction::<_, FlowError, _>(async move |conn| {
                let row: Record = flows::table
                    .find(id)
                    .for_update()
                    .select(Record::as_select())
                    .first(conn)
                    .await
                    .optional()?
                    .ok_or(FlowError::InvalidChallenge)?;
                let now = Utc::now();
                let browser_hash = auth::token_hash(nonce).ok_or(FlowError::InvalidChallenge)?;
                if !same_hash(&row.browser_hash, &browser_hash)
                    || row.member_id != session.map(|value| value.member.id)
                    || row.session_id != session.map(|value| value.id)
                    || session.is_some_and(|value| value.expires_at <= now)
                {
                    return Err(FlowError::InvalidChallenge);
                }
                if row.created_at > now {
                    return Err(FlowError::InvalidChallenge);
                }
                if row.expires_at <= now
                    || now - row.created_at >= crate::backend::dm_login::CODE_LIFETIME
                {
                    return Err(FlowError::Expired);
                }
                if row.claimed_at.is_some() || row.consumed_at.is_some() {
                    return Err(FlowError::InvalidChallenge);
                }
                if row.attempts >= MAX_ATTEMPTS {
                    return Err(FlowError::RateLimited);
                }
                // Actor budget survives reissue and browser changes. Serialize its
                // count with the comparison, including unsuccessful guesses.
                let key = api_login::hash(&format!("dm-login:verify:{}", row.actor_url));
                match super::members::consume_attempt_on(conn, "challenge_verify", &key, 10).await {
                    Ok(()) => (),
                    Err(auth::AuthError::RateLimited) => return Ok(Err(FlowError::RateLimited)),
                    Err(_) => return Err(FlowError::Unavailable),
                }
                if row.expires_at <= Utc::now() {
                    return Ok(Err(FlowError::Expired));
                }
                if !same_hash(&row.code_hash, code_hash) {
                    let attempts = row.attempts.saturating_add(1);
                    diesel::update(flows::table.find(id))
                        .set(flows::attempts.eq(attempts))
                        .execute(conn)
                        .await?;
                    // Commit the failed attempt; Err on the outer transaction rolls it back.
                    return Ok(Err(if attempts >= MAX_ATTEMPTS {
                        FlowError::RateLimited
                    } else {
                        FlowError::InvalidChallenge
                    }));
                }
                let claimed_at = now;
                let origin = safe_url(&row.actor_url)
                    .map_err(|_| FlowError::InvalidChallenge)?
                    .origin()
                    .ascii_serialization();
                let pending = Pending {
                    id: row.id,
                    provider: "dm".into(),
                    origin,
                    actor_url: row.actor_url.clone(),
                    handle: row.handle.clone(),
                    member_id: row.member_id,
                    session_id: row.session_id,
                    browser_hash: row.browser_hash.clone(),
                    state_hash: api_login::hash(&format!("fedkr-dm-login:{}", row.id)),
                    secret: row.code_hash.clone(),
                    created_at: row.created_at,
                    expires_at: row.expires_at,
                    claimed_at: Some(claimed_at),
                    consumed_at: None,
                };
                let inserted = diesel::insert_into(dm_api_logins::table)
                    .values((
                        dm_api_logins::id.eq(pending.id),
                        dm_api_logins::provider.eq(&pending.provider),
                        dm_api_logins::origin.eq(&pending.origin),
                        dm_api_logins::actor_url.eq(&pending.actor_url),
                        dm_api_logins::handle.eq(&pending.handle),
                        dm_api_logins::member_id.eq(pending.member_id),
                        dm_api_logins::session_id.eq(pending.session_id),
                        dm_api_logins::browser_hash.eq(&pending.browser_hash),
                        dm_api_logins::state_hash.eq(&pending.state_hash),
                        dm_api_logins::secret.eq(&pending.secret),
                        dm_api_logins::created_at.eq(pending.created_at),
                        dm_api_logins::expires_at.eq(pending.expires_at),
                        dm_api_logins::claimed_at.eq(pending.claimed_at),
                    ))
                    .on_conflict_do_nothing()
                    .execute(conn)
                    .await?;
                if inserted != 1 {
                    return Err(FlowError::InvalidChallenge);
                }
                diesel::update(flows::table.find(id))
                    .set(flows::claimed_at.eq(Some(claimed_at)))
                    .execute(conn)
                    .await?;
                Ok(Ok(Claimed {
                    pending,
                    actor: actor(&row),
                }))
            })
            .await?
    }

    pub(crate) async fn mark_dm_login_consumed(&self, id: Uuid) -> Result<(), StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        diesel::update(
            flows::table
                .find(id)
                .filter(flows::claimed_at.is_not_null())
                .filter(flows::consumed_at.is_null()),
        )
        .set(flows::consumed_at.eq(Some(Utc::now())))
        .execute(&mut conn)
        .await?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn dm_login_attempts(&self, id: Uuid) -> Result<Option<i32>, StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        Ok(flows::table
            .find(id)
            .select(flows::attempts)
            .first::<i32>(&mut conn)
            .await
            .optional()?)
    }
}
