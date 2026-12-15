use super::{
    schema::{
        federation_instance_keys as keys, member_auth_rate_limits as rates,
        member_link_challenges as challenges, member_linked_accounts as accounts,
        member_sessions as sessions, member_users as users,
    },
    Database, StoreError,
};
use crate::backend::{
    auth::{
        self, AuthError, AuthenticatedMember, AuthenticatedSession, MemberCredentials, SessionGrant,
    },
    federation::transport::safe_url,
    flow::{self, FlowError, LinkedAccount, ProofChallenge},
    identity::{ResolvedActor, VerifiedIdentity},
};
use chrono::{DateTime, Duration, Utc};
use diesel::{
    dsl::{case_when, exists, now},
    pg::expression::extensions::IntervalDsl,
    prelude::*,
    sql_types::{Integer, Timestamptz},
    upsert::excluded,
};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use sha2::{Digest, Sha256};
use uuid::Uuid;

mod legacy;
mod lifecycle;
pub(super) use lifecycle::authorize as authorize_action;

enum SessionAuthentication {
    Password,
    Federated,
    Preserve(AuthenticatedSession),
}

enum LoginEvidence<'a> {
    Post {
        id: Uuid,
        nonce: &'a str,
        code: &'a str,
        proof: &'a VerifiedIdentity,
        initial: &'a ProofChallenge,
    },
    Api {
        nonce: &'a str,
        proof: &'a crate::backend::api_login::Verified,
    },
}
impl LoginEvidence<'_> {
    fn actor(&self) -> &ResolvedActor {
        match self {
            Self::Post { proof, .. } => proof.actor(),
            Self::Api { proof, .. } => proof.actor(),
        }
    }
    fn verified_at(&self) -> DateTime<Utc> {
        match self {
            Self::Post { proof, .. } => proof.verified_at(),
            Self::Api { proof, .. } => proof.verified_at(),
        }
    }
    fn provider(&self) -> &str {
        match self {
            Self::Post { .. } => "activitypub_post",
            Self::Api { proof, .. } => proof.provider(),
        }
    }
}

#[derive(Queryable, Selectable)]
#[diesel(table_name = users)]
struct MemberRecord {
    id: Uuid,
    login_id: Option<String>,
    display_name: String,
    password_hash: Option<String>,
    is_banned: bool,
    created_at: DateTime<Utc>,
}
impl From<MemberRecord> for MemberCredentials {
    fn from(r: MemberRecord) -> Self {
        Self {
            id: r.id,
            login_id: r.login_id,
            display_name: r.display_name,
            password_hash: r.password_hash,
            is_banned: r.is_banned,
            created_at: r.created_at,
        }
    }
}
#[derive(Queryable, Selectable)]
#[diesel(table_name = challenges)]
struct ChallengeRecord {
    purpose: String,
    member_id: Option<Uuid>,
    session_id: Option<Uuid>,
    browser_binding_hash: Vec<u8>,
    code_hash: Vec<u8>,
    actor_url: String,
    handle: String,
    display_name: String,
    profile_url: String,
    outbox_url: String,
    actor_published_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    consumed_at: Option<DateTime<Utc>>,
}
impl From<ChallengeRecord> for ProofChallenge {
    fn from(r: ChallengeRecord) -> Self {
        Self {
            purpose: r.purpose,
            member_id: r.member_id,
            session_id: r.session_id,
            browser_binding_hash: r.browser_binding_hash,
            code_hash: r.code_hash,
            actor_url: r.actor_url,
            handle: r.handle,
            display_name: r.display_name,
            profile_url: r.profile_url,
            outbox_url: r.outbox_url,
            actor_published_at: r.actor_published_at,
            created_at: r.created_at,
            expires_at: r.expires_at,
            consumed_at: r.consumed_at,
        }
    }
}
#[derive(Queryable, Selectable)]
#[diesel(table_name = accounts)]
struct AccountRecord {
    id: Uuid,
    actor_url: String,
    handle: String,
    display_name: String,
    profile_url: String,
    is_public: bool,
    verified_at: DateTime<Utc>,
    account_created_at: Option<DateTime<Utc>>,
}

pub(crate) struct CreationDateTarget {
    pub(crate) id: Uuid,
    pub(crate) actor_url: String,
    pub(crate) handle: String,
}

impl From<AccountRecord> for LinkedAccount {
    fn from(r: AccountRecord) -> Self {
        Self {
            id: r.id,
            actor_url: r.actor_url,
            handle: r.handle,
            display_name: r.display_name,
            profile_url: r.profile_url,
            is_public: r.is_public,
            verified_at: r.verified_at,
            account_created_at: r.account_created_at,
        }
    }
}
impl From<diesel::result::Error> for AuthError {
    fn from(_: diesel::result::Error) -> Self {
        Self::Unavailable
    }
}
impl From<diesel::result::Error> for FlowError {
    fn from(_: diesel::result::Error) -> Self {
        Self::Unavailable
    }
}

async fn locked_member(
    conn: &mut AsyncPgConnection,
    id: Uuid,
) -> Result<MemberCredentials, AuthError> {
    users::table
        .find(id)
        // Serialize changes to this member without blocking foreign-key checks
        // of its immutable UUID. An owner waiting for a site lock must not also
        // block an administrator's deferred owner FK check at commit.
        .for_no_key_update()
        .select(MemberRecord::as_select())
        .first::<MemberRecord>(conn)
        .await
        .optional()?
        .map(Into::into)
        .ok_or(AuthError::Unauthenticated)
}
async fn persist_session(
    conn: &mut AsyncPgConnection,
    member: AuthenticatedMember,
    authentication: SessionAuthentication,
) -> Result<SessionGrant, AuthError> {
    let at = database_time(conn).await?;
    let (authenticated_at, federated_authenticated_at) = match authentication {
        SessionAuthentication::Password => (at, None),
        SessionAuthentication::Federated => (at, Some(at)),
        SessionAuthentication::Preserve(s) => (s.authenticated_at, s.federated_authenticated_at),
    };
    let grant = auth::new_session(member);
    diesel::insert_into(sessions::table)
        .values((
            sessions::id.eq(Uuid::new_v4()),
            sessions::member_id.eq(grant.member.id),
            sessions::token_hash.eq(auth::token_hash(&grant.token).expect("generated token")),
            sessions::expires_at.eq(grant.expires_at),
            sessions::authenticated_at.eq(authenticated_at),
            sessions::federated_authenticated_at.eq(federated_authenticated_at),
        ))
        .execute(conn)
        .await?;
    Ok(grant)
}

async fn database_time(conn: &mut AsyncPgConnection) -> Result<DateTime<Utc>, AuthError> {
    Ok(diesel::select(now.into_sql::<Timestamptz>())
        .get_result(conn)
        .await?)
}

async fn cleanup_rates(conn: &mut AsyncPgConnection, limit: i64) -> diesel::QueryResult<usize> {
    use diesel::sql_types::{Binary, Record, Text};
    type Key = Record<(Text, Binary)>;
    let old = diesel::alias!(rates as expired_rates);
    let keys = old
        .filter(old.field(rates::resets_at).le(now))
        .order(old.field(rates::resets_at))
        .limit(limit)
        .select(
            old.fields((rates::scope, rates::key_hash))
                .into_sql::<Key>(),
        );
    let key = (rates::scope, rates::key_hash).into_sql::<Key>();
    // Compare one record against an array of records. A subquery directly
    // inside ANY would require two separate output columns in PostgreSQL.
    diesel::delete(rates::table.filter(key.eq_any(diesel::dsl::array(keys))))
        .execute(conn)
        .await
}
async fn cleanup_challenges(
    conn: &mut AsyncPgConnection,
    limit: i64,
) -> diesel::QueryResult<usize> {
    let old = diesel::alias!(challenges as expired_challenges);
    let ids = old
        .filter(old.field(challenges::expires_at).le(now))
        .order(old.field(challenges::expires_at))
        .limit(limit)
        .select(old.field(challenges::id));
    diesel::delete(challenges::table.filter(challenges::id.eq_any(ids)))
        .execute(conn)
        .await
}
pub(super) async fn cleanup_expired(conn: &mut AsyncPgConnection) -> diesel::QueryResult<usize> {
    let rates = cleanup_rates(conn, 1000).await?;
    let challenges = cleanup_challenges(conn, 1000).await?;
    let sessions = {
        let old = diesel::alias!(sessions as expired_sessions);
        let ids = old
            .filter(old.field(sessions::expires_at).le(now))
            .order(old.field(sessions::expires_at))
            .limit(1000)
            .select(old.field(sessions::id));
        diesel::delete(sessions::table.filter(sessions::id.eq_any(ids)))
            .execute(conn)
            .await?
    };
    Ok(rates + challenges + sessions)
}

pub(super) async fn consume_attempt_on(
    conn: &mut AsyncPgConnection,
    scope: &str,
    hash: &[u8],
    limit: i32,
) -> Result<(), AuthError> {
    // Database time and one UPSERT retain atomic rate limits under racing requests.

    let reset = rates::resets_at.le(now);
    let next = case_when(reset, 1.into_sql::<Integer>())
        .when(rates::attempts.ge(1_000_000), 1_000_000)
        .otherwise(rates::attempts + 1);
    let count = diesel::insert_into(rates::table)
        .values((
            rates::scope.eq(scope),
            rates::key_hash.eq(hash),
            rates::attempts.eq(1),
            rates::resets_at.eq(now.into_sql::<Timestamptz>() + 15.minutes()),
        ))
        .on_conflict((rates::scope, rates::key_hash))
        .do_update()
        .set((
            rates::attempts.eq(next),
            rates::resets_at
                .eq(case_when(reset, excluded(rates::resets_at)).otherwise(rates::resets_at)),
        ))
        .returning(rates::attempts)
        .get_result::<i32>(conn)
        .await?;
    if count > limit {
        Err(AuthError::RateLimited)
    } else {
        Ok(())
    }
}

impl Database {
    pub(crate) async fn credentials_by_login(
        &self,
        login: &str,
    ) -> Result<Option<MemberCredentials>, StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        Ok(users::table
            .filter(users::login_id.eq(login))
            .select(MemberRecord::as_select())
            .first::<MemberRecord>(&mut conn)
            .await
            .optional()?
            .map(Into::into))
    }
    pub(crate) async fn credentials_by_session(
        &self,
        hash: &[u8],
    ) -> Result<Option<MemberCredentials>, StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        Ok(users::table
            .inner_join(sessions::table)
            .filter(sessions::token_hash.eq(hash))
            .filter(sessions::expires_at.gt(now))
            .filter(users::is_banned.eq(false))
            .select(MemberRecord::as_select())
            .first::<MemberRecord>(&mut conn)
            .await
            .optional()?
            .map(Into::into))
    }
    pub(crate) async fn session(
        &self,
        hash: &[u8],
    ) -> Result<Option<AuthenticatedSession>, StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        let row = users::table
            .inner_join(sessions::table)
            .filter(sessions::token_hash.eq(hash))
            .filter(sessions::expires_at.gt(now))
            .filter(users::is_banned.eq(false))
            .select((
                sessions::id,
                sessions::created_at,
                sessions::expires_at,
                sessions::authenticated_at,
                sessions::federated_authenticated_at,
                MemberRecord::as_select(),
            ))
            .first::<(
                Uuid,
                DateTime<Utc>,
                DateTime<Utc>,
                DateTime<Utc>,
                Option<DateTime<Utc>>,
                MemberRecord,
            )>(&mut conn)
            .await
            .optional()?;
        Ok(row.map(
            |(id, created_at, expires_at, authenticated_at, federated_authenticated_at, r)| {
                AuthenticatedSession {
                    id,
                    created_at,
                    expires_at,
                    authenticated_at,
                    federated_authenticated_at,
                    member: MemberCredentials::from(r).member(),
                }
            },
        ))
    }
    pub(crate) async fn revoke(&self, hash: &[u8]) -> Result<(), StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        diesel::delete(sessions::table.filter(sessions::token_hash.eq(hash)))
            .execute(&mut conn)
            .await?;
        Ok(())
    }
    pub(crate) async fn session_active(
        &self,
        session: &AuthenticatedSession,
    ) -> Result<bool, StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        Ok(diesel::select(exists(
            sessions::table
                .inner_join(users::table)
                .filter(sessions::id.eq(session.id))
                .filter(users::id.eq(session.member.id))
                .filter(sessions::expires_at.gt(now))
                .filter(users::is_banned.eq(false)),
        ))
        .get_result(&mut conn)
        .await?)
    }
    pub(crate) async fn set_credentials(
        &self,
        session: &AuthenticatedSession,
        login: &str,
        hash: &str,
    ) -> Result<SessionGrant, AuthError> {
        let mut conn = self.pool.get().await.map_err(|_| AuthError::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                let current = locked_member(conn, session.member.id).await?;
                if current.is_banned {
                    return Err(AuthError::Unauthenticated);
                }
                if current.login_id.is_some() || current.password_hash.is_some() {
                    return Err(AuthError::CredentialAlreadySet);
                }
                let active = sessions::table
                    .find(session.id)
                    .filter(sessions::member_id.eq(current.id))
                    .filter(sessions::expires_at.gt(now))
                    .filter(sessions::authenticated_at.gt(Utc::now() - Duration::minutes(15)))
                    .for_update()
                    .select(sessions::id)
                    .first::<Uuid>(conn)
                    .await
                    .optional()?;
                if active.is_none() {
                    return Err(AuthError::Unauthenticated);
                }
                let updated = diesel::update(users::table.find(current.id))
                    .set((
                        users::login_id.eq(Some(login)),
                        users::password_hash.eq(Some(hash)),
                        users::updated_at.eq(now),
                    ))
                    .returning(MemberRecord::as_returning())
                    .get_result::<MemberRecord>(conn)
                    .await;
                let member = match updated {
                    Ok(row) => MemberCredentials::from(row).member(),
                    Err(diesel::result::Error::DatabaseError(
                        diesel::result::DatabaseErrorKind::UniqueViolation,
                        info,
                    )) if info.constraint_name() == Some("member_users_login_id_key") => {
                        return Err(AuthError::LoginIdTaken)
                    }
                    Err(_) => return Err(AuthError::Unavailable),
                };
                diesel::delete(sessions::table.filter(sessions::member_id.eq(member.id)))
                    .execute(conn)
                    .await?;
                persist_session(
                    conn,
                    member,
                    SessionAuthentication::Preserve(session.clone()),
                )
                .await
            })
            .await
    }
    pub(crate) async fn login_session(
        &self,
        verified: &MemberCredentials,
    ) -> Result<SessionGrant, AuthError> {
        let mut conn = self.pool.get().await.map_err(|_| AuthError::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                let current = locked_member(conn, verified.id).await.map_err(|e| {
                    if e == AuthError::Unauthenticated {
                        AuthError::InvalidCredentials
                    } else {
                        e
                    }
                })?;
                if current.is_banned || current.password_hash != verified.password_hash {
                    return Err(AuthError::InvalidCredentials);
                }
                persist_session(conn, current.member(), SessionAuthentication::Password).await
            })
            .await
    }
    pub(crate) async fn change_credentials(
        &self,
        verified: &MemberCredentials,
        session_hash: &[u8],
        next: &str,
    ) -> Result<SessionGrant, AuthError> {
        let mut conn = self.pool.get().await.map_err(|_| AuthError::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                let current = locked_member(conn, verified.id).await?;
                if current.is_banned || current.password_hash != verified.password_hash {
                    return Err(AuthError::Unauthenticated);
                }
                let active = sessions::table
                    .filter(sessions::token_hash.eq(session_hash))
                    .filter(sessions::member_id.eq(current.id))
                    .filter(sessions::expires_at.gt(now))
                    .for_update()
                    .select(sessions::id)
                    .first::<Uuid>(conn)
                    .await
                    .optional()?;
                if active.is_none() {
                    return Err(AuthError::Unauthenticated);
                }
                diesel::update(users::table.find(current.id))
                    .set((
                        users::password_hash.eq(Some(next)),
                        users::updated_at.eq(now),
                    ))
                    .execute(conn)
                    .await?;
                diesel::delete(sessions::table.filter(sessions::member_id.eq(current.id)))
                    .execute(conn)
                    .await?;
                persist_session(conn, current.member(), SessionAuthentication::Password).await
            })
            .await
    }
    pub(crate) async fn consume_attempt(
        &self,
        scope: &str,
        hash: &[u8],
        limit: i32,
    ) -> Result<(), AuthError> {
        let mut conn = self.pool.get().await.map_err(|_| AuthError::Unavailable)?;
        cleanup_rates(&mut conn, 128).await?;
        consume_attempt_on(&mut conn, scope, hash, limit).await
    }
    pub(crate) async fn cleanup_members(&self) -> Result<u64, StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        Ok(cleanup_expired(&mut conn).await? as u64)
    }
    pub(crate) async fn challenge(&self, id: Uuid) -> Result<Option<ProofChallenge>, StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        Ok(challenges::table
            .find(id)
            .select(ChallengeRecord::as_select())
            .first::<ChallengeRecord>(&mut conn)
            .await
            .optional()?
            .map(Into::into))
    }
    pub(crate) async fn create_challenge(
        &self,
        id: Uuid,
        actor: &ResolvedActor,
        browser_hash: &[u8],
        code_hash: &[u8],
        session: Option<&AuthenticatedSession>,
    ) -> Result<DateTime<Utc>, StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        cleanup_challenges(&mut conn, 128).await?;
        Ok(diesel::insert_into(challenges::table)
            .values((
                challenges::id.eq(id),
                challenges::purpose.eq(if session.is_some() { "link" } else { "login" }),
                challenges::member_id.eq(session.map(|s| s.member.id)),
                challenges::session_id.eq(session.map(|s| s.id)),
                challenges::browser_binding_hash.eq(browser_hash),
                challenges::code_hash.eq(code_hash),
                challenges::actor_url.eq(&actor.id),
                challenges::handle.eq(&actor.handle),
                challenges::display_name.eq(flow::display_name(actor)),
                challenges::profile_url.eq(actor.profile_url.as_deref().unwrap_or(&actor.id)),
                challenges::outbox_url.eq(&actor.outbox),
                challenges::actor_published_at.eq(actor.published),
                challenges::expires_at.eq(now.into_sql::<Timestamptz>() + 10.minutes()),
            ))
            .returning(challenges::expires_at)
            .get_result(&mut conn)
            .await?)
    }
    pub(crate) async fn complete_proof(
        &self,
        id: Uuid,
        nonce: &str,
        code: &str,
        session: Option<&AuthenticatedSession>,
        proof: &VerifiedIdentity,
        initial: &ProofChallenge,
    ) -> Result<SessionGrant, FlowError> {
        self.complete_login(
            session,
            LoginEvidence::Post {
                id,
                nonce,
                code,
                proof,
                initial,
            },
        )
        .await
    }
    pub(crate) async fn complete_api_login(
        &self,
        nonce: &str,
        session: Option<&AuthenticatedSession>,
        proof: &crate::backend::api_login::Verified,
    ) -> Result<SessionGrant, FlowError> {
        self.complete_login(session, LoginEvidence::Api { nonce, proof })
            .await
    }
    async fn complete_login(
        &self,
        session: Option<&AuthenticatedSession>,
        evidence: LoginEvidence<'_>,
    ) -> Result<SessionGrant, FlowError> {
        let mut conn = self.pool.get().await.map_err(|_| FlowError::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                let actor = evidence.actor();
                let verified_at = evidence.verified_at();
                // Serialize actor creation, then user -> session -> challenge. This
                // lock order matches credential rotation and its cascading deletes.
                let actor_digest = Sha256::digest(actor.id.as_bytes());
                let key = i64::from_be_bytes(actor_digest[..8].try_into().expect("SHA-256"));
                diesel::select(super::pg_advisory_xact_lock(key))
                    .execute(conn)
                    .await?;
                let legacy_claim = legacy::lookup(conn, &actor.handle, &actor.id).await?;
                let owners = accounts::table
                    .filter(
                        accounts::actor_url
                            .eq(&actor.id)
                            .or(accounts::handle.eq(&actor.handle)),
                    )
                    .select((accounts::member_id, accounts::actor_url))
                    .load::<(Uuid, String)>(conn)
                    .await?;
                if owners.iter().any(|(_, id)| id != &actor.id)
                    || owners.len() > 1
                    || session
                        .is_some_and(|s| owners.iter().any(|(member, _)| *member != s.member.id))
                {
                    return Err(FlowError::AlreadyLinked);
                }
                legacy::validate(legacy_claim.as_ref(), &actor.id, &owners, session)?;
                let target = session
                    .map(|s| s.member.id)
                    .or_else(|| owners.as_slice().first().map(|(id, _)| *id))
                    .or_else(|| legacy_claim.as_ref().map(|c| c.member_id));
                let member = if let Some(id) = target {
                    let row = locked_member(conn, id).await?;
                    if row.is_banned {
                        return Err(FlowError::Unauthenticated);
                    }
                    row.member()
                } else {
                    let row = diesel::insert_into(users::table)
                        .values((
                            users::id.eq(Uuid::new_v4()),
                            users::display_name.eq(flow::display_name(actor)),
                        ))
                        .returning(MemberRecord::as_returning())
                        .get_result::<MemberRecord>(conn)
                        .await?;
                    MemberCredentials::from(row).member()
                };
                // Unlink/withdraw serialize on the member row too. A login may
                // have read its owner before waiting for that lock; never
                // reattach an identity using that stale ownership snapshot.
                let current_owners = accounts::table
                    .filter(
                        accounts::actor_url
                            .eq(&actor.id)
                            .or(accounts::handle.eq(&actor.handle)),
                    )
                    .select((accounts::member_id, accounts::actor_url))
                    .load::<(Uuid, String)>(conn)
                    .await?;
                if current_owners != owners {
                    return Err(FlowError::Unauthenticated);
                }
                if legacy::lookup(conn, &actor.handle, &actor.id).await? != legacy_claim {
                    // A different actor may have claimed the same legacy handle
                    // while this request waited for its member lock.
                    return Err(FlowError::LegacyIdentity);
                }
                if let Some(session) = session {
                    let active = sessions::table
                        .find(session.id)
                        .filter(sessions::member_id.eq(member.id))
                        .filter(sessions::expires_at.gt(now))
                        .for_update()
                        .select(sessions::id)
                        .first::<Uuid>(conn)
                        .await
                        .optional()?;
                    if active.is_none() {
                        return Err(FlowError::Unauthenticated);
                    }
                    if owners.is_empty() {
                        // Otherwise an old stolen session could attach a new
                        // attacker-owned identity, then "reauthenticate" it.
                        lifecycle::authorize(conn, session, true).await?;
                    }
                }
                match &evidence {
                    LoginEvidence::Post {
                        id,
                        nonce,
                        code,
                        proof,
                        initial,
                    } => {
                        let locked: ProofChallenge = challenges::table
                            .find(*id)
                            .for_update()
                            .select(ChallengeRecord::as_select())
                            .first::<ChallengeRecord>(conn)
                            .await
                            .optional()?
                            .ok_or(FlowError::InvalidChallenge)?
                            .into();
                        if locked.actor_url != initial.actor_url || locked.handle != initial.handle
                        {
                            return Err(FlowError::InvalidChallenge);
                        }
                        flow::validate_binding(&locked, nonce, code, session, Utc::now())?;
                        flow::validate_proof(&locked, proof, Utc::now())?;
                    }
                    LoginEvidence::Api { nonce, proof } => {
                        super::api_login::consume(conn, proof, nonce, session).await?
                    }
                }
                let origin = safe_url(&actor.id)
                    .map_err(|_| FlowError::InvalidChallenge)?
                    .origin()
                    .ascii_serialization();
                let attach = diesel::insert_into(accounts::table)
                    .values((
                        accounts::id.eq(Uuid::new_v4()),
                        accounts::member_id.eq(member.id),
                        accounts::actor_url.eq(&actor.id),
                        accounts::handle.eq(&actor.handle),
                        accounts::display_name.eq(flow::display_name(actor)),
                        accounts::profile_url.eq(actor.profile_url.as_deref().unwrap_or(&actor.id)),
                        accounts::provider.eq(evidence.provider()),
                        accounts::provider_origin.eq(origin),
                        accounts::provider_subject_id.eq(&actor.id),
                        accounts::verified_at.eq(verified_at),
                        accounts::account_created_at.eq(actor.published),
                        accounts::account_created_at_verified_at
                            .eq(actor.published.map(|_| verified_at)),
                    ))
                    .on_conflict(accounts::actor_url)
                    .do_update()
                    .set((
                        accounts::handle.eq(excluded(accounts::handle)),
                        accounts::display_name.eq(excluded(accounts::display_name)),
                        accounts::profile_url.eq(excluded(accounts::profile_url)),
                        accounts::verified_at.eq(excluded(accounts::verified_at)),
                        accounts::account_created_at.eq(case_when(
                            excluded(accounts::account_created_at).is_not_null(),
                            excluded(accounts::account_created_at),
                        )
                        .otherwise(accounts::account_created_at)),
                        accounts::account_created_at_verified_at.eq(case_when(
                            excluded(accounts::account_created_at_verified_at).is_not_null(),
                            excluded(accounts::account_created_at_verified_at),
                        )
                        .otherwise(accounts::account_created_at_verified_at)),
                        accounts::updated_at.eq(now),
                    ));
                let attach = diesel::query_dsl::methods::FilterDsl::filter(
                    attach,
                    accounts::member_id.eq(excluded(accounts::member_id)),
                )
                .execute(conn)
                .await;
                match attach {
                    Ok(1) => {}
                    Ok(_)
                    | Err(diesel::result::Error::DatabaseError(
                        diesel::result::DatabaseErrorKind::UniqueViolation,
                        _,
                    )) => return Err(FlowError::AlreadyLinked),
                    Err(_) => return Err(FlowError::Unavailable),
                }
                if let LoginEvidence::Post { id, proof, .. } = &evidence {
                    let consumed = diesel::update(
                        challenges::table
                            .find(*id)
                            .filter(challenges::consumed_at.is_null())
                            .filter(challenges::expires_at.gt(now)),
                    )
                    .set((
                        challenges::consumed_at.eq(Some(Utc::now())),
                        challenges::verified_post_url.eq(Some(proof.post_id())),
                    ))
                    .execute(conn)
                    .await?;
                    if consumed != 1 {
                        return Err(FlowError::InvalidChallenge);
                    }
                }
                legacy::pin_identity(conn, legacy_claim.as_ref(), &actor.id, verified_at).await?;
                let authentication = if session.is_none() || !owners.is_empty() {
                    SessionAuthentication::Federated
                } else {
                    // Proving ownership of a newly added identity does not
                    // prove ownership of the existing membership again.
                    SessionAuthentication::Preserve(session.expect("link session").clone())
                };
                let grant = persist_session(conn, member, authentication).await?;
                if let Some(session) = session {
                    diesel::delete(sessions::table.find(session.id))
                        .execute(conn)
                        .await?;
                }
                Ok(grant)
            })
            .await
    }
    pub(crate) async fn linked_accounts(
        &self,
        member: Uuid,
    ) -> Result<Vec<LinkedAccount>, StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        Ok(accounts::table
            .filter(accounts::member_id.eq(member))
            .order((accounts::created_at, accounts::id))
            .select(AccountRecord::as_select())
            .load::<AccountRecord>(&mut conn)
            .await?
            .into_iter()
            .map(Into::into)
            .collect())
    }

    /// Return only owner-scoped linked accounts whose creation date is still
    /// unknown. The limit is applied in SQL before any remote work starts.
    pub(crate) async fn creation_date_targets(
        &self,
        session: &AuthenticatedSession,
        limit: i64,
    ) -> Result<Vec<CreationDateTarget>, AuthError> {
        let mut conn = self.pool.get().await.map_err(|_| AuthError::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                let current = authorize_action(conn, session, false).await?;
                Ok(accounts::table
                    .filter(accounts::member_id.eq(current.id))
                    .filter(accounts::account_created_at.is_null())
                    .order((accounts::created_at, accounts::id))
                    .limit(limit)
                    .select((accounts::id, accounts::actor_url, accounts::handle))
                    .load::<(Uuid, String, String)>(conn)
                    .await?
                    .into_iter()
                    .map(|(id, actor_url, handle)| CreationDateTarget {
                        id,
                        actor_url,
                        handle,
                    })
                    .collect())
            })
            .await
    }

    /// Persist only a date fetched for the exact owner/account identity that
    /// was read before network I/O. Removed, foreign, or changed rows cannot
    /// be updated; an already-filled row is left untouched.
    pub(crate) async fn persist_creation_date_if_missing(
        &self,
        session: &AuthenticatedSession,
        account_id: Uuid,
        actor_url: &str,
        handle: &str,
        date: DateTime<Utc>,
    ) -> Result<bool, AuthError> {
        if date > Utc::now() {
            return Err(AuthError::Unavailable);
        }
        let mut conn = self.pool.get().await.map_err(|_| AuthError::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                let current = authorize_action(conn, session, false).await?;
                let row = accounts::table
                    .find(account_id)
                    .filter(accounts::member_id.eq(current.id))
                    .for_update()
                    .select((
                        accounts::actor_url,
                        accounts::handle,
                        accounts::account_created_at,
                    ))
                    .first::<(String, String, Option<DateTime<Utc>>)>(conn)
                    .await
                    .optional()?;
                let Some((stored_actor, stored_handle, stored_date)) = row else {
                    return Err(AuthError::AccountNotFound);
                };
                if stored_actor != actor_url || stored_handle != handle {
                    return Err(AuthError::AccountNotFound);
                }
                if stored_date.is_some() {
                    return Ok(false);
                }
                diesel::update(
                    accounts::table
                        .find(account_id)
                        .filter(accounts::member_id.eq(current.id))
                        .filter(accounts::actor_url.eq(actor_url))
                        .filter(accounts::handle.eq(handle))
                        .filter(accounts::account_created_at.is_null()),
                )
                .set((
                    accounts::account_created_at.eq(Some(date)),
                    accounts::account_created_at_verified_at.eq(Some(Utc::now())),
                    accounts::updated_at.eq(now),
                ))
                .execute(conn)
                .await?;
                Ok(true)
            })
            .await
    }
    pub async fn signing_key(&self) -> Result<String, StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        Ok(keys::table
            .find(true)
            .select(keys::private_key_pem)
            .first(&mut conn)
            .await?)
    }
    pub async fn ensure_signing_key(&self) -> Result<(), StoreError> {
        let present: bool = {
            let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
            diesel::select(exists(keys::table.select(keys::singleton)))
                .get_result(&mut conn)
                .await?
        };
        if present {
            return Ok(());
        }
        let pem = tokio::task::spawn_blocking(|| {
            use rsa::pkcs8::{EncodePrivateKey, LineEnding};
            rsa::PrivateKey::new(&mut rand10::rngs::SysRng, 2048)
                .map_err(|_| StoreError)?
                .to_pkcs8_pem(LineEnding::LF)
                .map(|v| v.to_string())
                .map_err(|_| StoreError)
        })
        .await
        .map_err(|_| StoreError)??;
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        diesel::insert_into(keys::table)
            .values((keys::singleton.eq(true), keys::private_key_pem.eq(pem)))
            .on_conflict_do_nothing()
            .execute(&mut conn)
            .await?;
        Ok(())
    }
}
