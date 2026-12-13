//! Persistence and one-shot claims. OAuth registration is reserved BEFORE remote I/O.
use super::{Database, StoreError};
use crate::backend::{
    api_login::{Pending, Verified},
    auth::AuthenticatedSession,
    flow::FlowError,
};
use chrono::{DateTime, Utc};
use diesel::{dsl::now, prelude::*};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

diesel::table! {
    member_oauth_clients (origin, redirect_uri) {
        origin -> Text, redirect_uri -> Text, state -> Text, credentials -> Nullable<Bytea>, created_at -> Timestamptz,
    }
}
diesel::table! {
    member_api_logins (id) {
        id -> Uuid, provider -> Text, origin -> Text, actor_url -> Text, handle -> Text,
        member_id -> Nullable<Uuid>, session_id -> Nullable<Uuid>, browser_hash -> Bytea, state_hash -> Bytea,
        secret -> Bytea, created_at -> Timestamptz, expires_at -> Timestamptz,
        claimed_at -> Nullable<Timestamptz>, consumed_at -> Nullable<Timestamptz>,
    }
}
use member_api_logins as flows;
use member_oauth_clients as clients;
#[derive(Queryable, Selectable)]
#[diesel(table_name = member_api_logins)]
struct Record {
    id: Uuid,
    provider: String,
    origin: String,
    actor_url: String,
    handle: String,
    member_id: Option<Uuid>,
    session_id: Option<Uuid>,
    browser_hash: Vec<u8>,
    state_hash: Vec<u8>,
    secret: Vec<u8>,
    created_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    claimed_at: Option<DateTime<Utc>>,
    consumed_at: Option<DateTime<Utc>>,
}
impl From<Record> for Pending {
    fn from(r: Record) -> Self {
        Self {
            id: r.id,
            provider: r.provider,
            origin: r.origin,
            actor_url: r.actor_url,
            handle: r.handle,
            member_id: r.member_id,
            session_id: r.session_id,
            browser_hash: r.browser_hash,
            state_hash: r.state_hash,
            secret: r.secret,
            created_at: r.created_at,
            expires_at: r.expires_at,
            claimed_at: r.claimed_at,
            consumed_at: r.consumed_at,
        }
    }
}
impl Database {
    pub(crate) async fn oauth_client(
        &self,
        origin: &str,
        redirect: &str,
    ) -> Result<Option<(String, Option<Vec<u8>>)>, StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        Ok(clients::table
            .find((origin, redirect))
            .select((clients::state, clients::credentials))
            .first(&mut conn)
            .await
            .optional()?)
    }
    pub(crate) async fn reserve_oauth_client(
        &self,
        origin: &str,
        redirect: &str,
    ) -> Result<bool, StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        (&mut *conn)
            .transaction::<_, StoreError, _>(async move |conn| {
                // Global cap and unique key prevent both accidental and concurrent registration storms.
                diesel::select(super::pg_advisory_xact_lock(6810476213340_i64))
                    .execute(conn)
                    .await?;
                let count = clients::table
                    .filter(clients::created_at.gt(Utc::now() - chrono::Duration::hours(24)))
                    .count()
                    .get_result::<i64>(conn)
                    .await?;
                if count >= 20 {
                    return Ok(false);
                }
                Ok(diesel::insert_into(clients::table)
                    .values((
                        clients::origin.eq(origin),
                        clients::redirect_uri.eq(redirect),
                    ))
                    .on_conflict_do_nothing()
                    .execute(conn)
                    .await?
                    == 1)
            })
            .await
    }
    pub(crate) async fn save_oauth_client(
        &self,
        origin: &str,
        redirect: &str,
        bytes: &[u8],
    ) -> Result<(), StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        let n = diesel::update(
            clients::table
                .find((origin, redirect))
                .filter(clients::state.eq("pending")),
        )
        .set((
            clients::state.eq("ready"),
            clients::credentials.eq(Some(bytes)),
        ))
        .execute(&mut conn)
        .await?;
        if n == 1 {
            Ok(())
        } else {
            Err(StoreError)
        }
    }
    pub(crate) async fn fail_oauth_client(
        &self,
        origin: &str,
        redirect: &str,
    ) -> Result<(), StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        diesel::update(
            clients::table
                .find((origin, redirect))
                .filter(clients::state.eq("pending")),
        )
        .set(clients::state.eq("failed"))
        .execute(&mut conn)
        .await?;
        Ok(())
    }
    pub(crate) async fn create_api_login(&self, p: &Pending) -> Result<(), StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        // Never clean registered apps: their existence is also a remote-side effect.
        let expired = flows::table
            .select(flows::id)
            .filter(flows::expires_at.lt(now))
            .limit(256)
            .load::<Uuid>(&mut conn)
            .await?;
        diesel::delete(flows::table.filter(flows::id.eq_any(expired)))
            .execute(&mut conn)
            .await?;
        diesel::insert_into(flows::table)
            .values((
                flows::id.eq(p.id),
                flows::provider.eq(&p.provider),
                flows::origin.eq(&p.origin),
                flows::actor_url.eq(&p.actor_url),
                flows::handle.eq(&p.handle),
                flows::member_id.eq(p.member_id),
                flows::session_id.eq(p.session_id),
                flows::browser_hash.eq(&p.browser_hash),
                flows::state_hash.eq(&p.state_hash),
                flows::secret.eq(&p.secret),
                flows::created_at.eq(p.created_at),
                flows::expires_at.eq(p.expires_at),
            ))
            .execute(&mut conn)
            .await?;
        Ok(())
    }
    pub(crate) async fn claim_api_login(
        &self,
        state_hash: &[u8],
        nonce: &str,
        session: Option<&AuthenticatedSession>,
    ) -> Result<Pending, FlowError> {
        let mut conn = self.pool.get().await.map_err(|_| FlowError::Unavailable)?;
        (&mut *conn)
            .transaction::<_, FlowError, _>(async move |conn| {
                let row: Pending = flows::table
                    .filter(flows::state_hash.eq(state_hash))
                    .for_update()
                    .select(Record::as_select())
                    .first::<Record>(conn)
                    .await
                    .optional()?
                    .ok_or(FlowError::InvalidChallenge)?
                    .into();
                if !row.binding(nonce, session) {
                    return Err(FlowError::InvalidChallenge);
                }
                if row.expires_at <= Utc::now()
                    || row.created_at > Utc::now()
                    || row.claimed_at.is_some()
                    || row.consumed_at.is_some()
                {
                    return Err(FlowError::Expired);
                }
                // Only one request may exchange this code / check this MiAuth session.
                diesel::update(flows::table.find(row.id))
                    .set(flows::claimed_at.eq(Some(Utc::now())))
                    .execute(conn)
                    .await?;
                Ok(row)
            })
            .await
    }
}
/// Called inside the SAME transaction as membership attachment and session issuance.
pub(super) async fn cancel_actor(
    conn: &mut AsyncPgConnection,
    actor: &str,
) -> Result<(), diesel::result::Error> {
    let origin = url::Url::parse(actor)
        .map(|u| u.origin().ascii_serialization())
        .unwrap_or_default();
    use super::dm_login::member_dm_logins as dm;
    diesel::delete(dm::table.filter(dm::actor_url.eq(actor)))
        .execute(conn)
        .await?;
    // Server-first attempts do not know their account yet. Conservatively
    // invalidate outstanding unbound approvals at this origin on identity removal.
    diesel::delete(
        flows::table.filter(
            flows::actor_url
                .eq(actor)
                .or(flows::actor_url.eq("").and(flows::origin.eq(origin))),
        ),
    )
    .execute(conn)
    .await?;
    Ok(())
}
pub(super) async fn cancel_member(
    conn: &mut AsyncPgConnection,
    member: Uuid,
) -> Result<(), diesel::result::Error> {
    use super::schema::member_linked_accounts as accounts;
    let actors = accounts::table
        .filter(accounts::member_id.eq(member))
        .select(accounts::actor_url)
        .load::<String>(conn)
        .await?;
    for actor in actors {
        cancel_actor(conn, &actor).await?;
    }
    Ok(())
}

pub(super) async fn consume(
    conn: &mut AsyncPgConnection,
    proof: &Verified,
    nonce: &str,
    session: Option<&AuthenticatedSession>,
) -> Result<(), FlowError> {
    let row: Pending = flows::table
        .find(proof.pending().id)
        .for_update()
        .select(Record::as_select())
        .first::<Record>(conn)
        .await
        .optional()?
        .ok_or(FlowError::InvalidChallenge)?
        .into();
    let original = proof.pending();
    if !row.binding(nonce, session)
        || row.consumed_at.is_some()
        || row.claimed_at.is_none()
        || row.expires_at <= Utc::now()
        || proof.verified_at() < row.created_at
        || proof.verified_at() >= row.expires_at
        || row.actor_url != original.actor_url
        || row.handle != original.handle
        || (!row.actor_url.is_empty() && row.actor_url != proof.actor().id)
        || (!row.handle.is_empty() && row.handle != proof.actor().handle)
        || row.provider != original.provider
        || row.origin != original.origin
        || row.state_hash != original.state_hash
        || row.secret != original.secret
    {
        return Err(FlowError::InvalidChallenge);
    }
    diesel::update(flows::table.find(row.id))
        .set((
            flows::consumed_at.eq(Some(Utc::now())),
            flows::secret.eq(Vec::<u8>::new()),
        ))
        .execute(conn)
        .await?;
    Ok(())
}
