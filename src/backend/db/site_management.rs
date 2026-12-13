//! Owner writes: member -> session -> site -> detail -> challenge lock order.
//! Remote verification never holds a transaction open; all authority is rechecked.
use super::{
    members::authorize_action,
    schema::{
        directory_jobs as jobs, directory_owner_challenges as owners,
        directory_site_details as details, directory_site_edits as edits, directory_sites as sites,
    },
    text_or, Database,
};
use crate::{
    backend::{
        auth::AuthenticatedSession,
        site_management::{Error, ValidatedEdit, VerifiedDns},
    },
    directory::management::{OwnedPage, OwnedSite, RefreshState, RefreshStatus, SiteEdit},
};
use diesel::{
    dsl::{array_to_string, now},
    pg::expression::extensions::IntervalDsl,
    prelude::*,
    sql_types::{BigInt, Bool, Nullable, Text, Timestamptz, Uuid as SqlUuid},
};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;
mod api;
mod moderation;

impl From<diesel::result::Error> for Error {
    fn from(_: diesel::result::Error) -> Self {
        Self::Unavailable
    }
}

#[derive(QueryableByName)]
struct OwnerRow {
    #[diesel(sql_type=SqlUuid)]
    site_id: Uuid,
    #[diesel(sql_type=Nullable<SqlUuid>)]
    owner_id: Option<Uuid>,
    #[diesel(sql_type=Nullable<Text>)]
    owner_method: Option<String>,
    #[diesel(sql_type=BigInt)]
    revision: i64,
    #[diesel(sql_type=Bool)]
    force_hidden: bool,
    #[diesel(sql_type=Bool)]
    closed: bool,
    #[diesel(sql_type=Bool)]
    hidden: bool,
    #[diesel(sql_type=Nullable<Bool>)]
    invite_only: Option<bool>,
    #[diesel(sql_type=diesel::sql_types::Jsonb)]
    snapshot: serde_json::Value,
}
// Only writes need PostgreSQL's whole-row snapshot and FOR UPDATE OF d.
// Keep the audit complete even when columns are added outside the edit form.
const SELECT: &str = "SELECT s.id AS site_id,d.owner_id,d.owner_method,d.revision,
    s.is_force_hidden AS force_hidden,s.is_closed AS closed,s.is_hidden AS hidden,d.invite_only,
    jsonb_build_object('site',to_jsonb(s),'details',to_jsonb(d)) AS snapshot
    FROM directory_sites s JOIN directory_site_details d ON d.site_id=s.id";

#[derive(Queryable)]
struct RefreshRow {
    state: Option<String>,
    failed: bool,
    requested_at: Option<chrono::DateTime<chrono::Utc>>,
}
impl RefreshRow {
    fn status(self) -> Result<Option<RefreshStatus>, Error> {
        let state = match self.state.as_deref() {
            None => return Ok(None),
            Some("pending") => RefreshState::Pending,
            Some("running") => RefreshState::Running,
            Some("complete") if !self.failed => RefreshState::Complete,
            Some("dead" | "complete" | "failed") => RefreshState::Failed,
            _ => return Err(Error::Unavailable),
        };
        let requested_at = self.requested_at.ok_or(Error::Unavailable)?.to_rfc3339();
        Ok(Some(RefreshStatus {
            state,
            requested_at,
        }))
    }
}

#[derive(Queryable)]
struct OwnedRow {
    domain: String,
    revision: i64,
    owner_method: Option<String>,
    force_hidden: bool,
    closed: bool,
    name: String,
    description: String,
    rules: String,
    language: String,
    tags: String,
    owner_comment: String,
    invite_only: Option<bool>,
    approval_required: Option<bool>,
    hidden: bool,
    refresh: RefreshRow,
}
impl OwnedRow {
    fn dto(self) -> Result<OwnedSite, Error> {
        Ok(OwnedSite {
            domain: self.domain,
            revision: self.revision,
            owner_method: self.owner_method,
            force_hidden: self.force_hidden,
            closed: self.closed,
            edit: SiteEdit {
                name: self.name,
                description: self.description,
                rules: self.rules,
                language: self.language,
                tags: self.tags,
                owner_comment: self.owner_comment,
                invite_only: self.invite_only,
                approval_required: self.approval_required,
                hidden: self.hidden,
            },
            refresh: self.refresh.status()?,
        })
    }
}

async fn set_owner(
    conn: &mut AsyncPgConnection,
    site_id: Uuid,
    owner: Option<(Uuid, &str)>,
) -> Result<(), Error> {
    let (id, method) = owner.unzip();
    diesel::update(details::table.find(site_id))
        .set((
            details::owner_id.eq(id),
            details::owner_method.eq(method),
            details::revision.eq(details::revision + 1),
            details::updated_at.eq(now),
        ))
        .execute(conn)
        .await?;
    Ok(())
}
async fn clear_proof(
    conn: &mut AsyncPgConnection,
    member: Uuid,
    domain: &str,
) -> Result<(), Error> {
    diesel::delete(
        owners::table
            .filter(owners::member_id.eq(member))
            .filter(owners::domain.eq(domain)),
    )
    .execute(conn)
    .await?;
    Ok(())
}

async fn pending(
    conn: &mut AsyncPgConnection,
    session: &AuthenticatedSession,
    id: Uuid,
    hash: &[u8],
) -> Result<String, Error> {
    owners::table
        .find(id)
        .filter(owners::member_id.eq(session.member.id))
        .filter(owners::session_id.eq(session.id))
        .filter(owners::code_hash.eq(hash))
        .filter(owners::expires_at.gt(now))
        .select(owners::domain)
        .for_update()
        .first(conn)
        .await
        .optional()?
        .ok_or(Error::InvalidChallenge)
}
async fn locked_site(conn: &mut AsyncPgConnection, domain: &str) -> Result<OwnerRow, Error> {
    let id = sites::table
        .filter(sites::domain.eq(domain))
        .select(sites::id)
        .for_update()
        .first::<Uuid>(conn)
        .await
        .optional()?
        .ok_or(Error::NotOwned)?;
    diesel::insert_into(details::table)
        .values(details::site_id.eq(id))
        .on_conflict_do_nothing()
        .execute(conn)
        .await?;
    Ok(
        diesel::sql_query(format!("{SELECT} WHERE s.id=$1 FOR UPDATE OF d"))
            .bind::<SqlUuid, _>(id)
            .get_result(conn)
            .await?,
    )
}
async fn audit(
    conn: &mut AsyncPgConnection,
    row: &OwnerRow,
    actor: Uuid,
    action: &str,
) -> Result<(), Error> {
    diesel::insert_into(edits::table)
        .values((
            edits::id.eq(Uuid::new_v4()),
            edits::site_id.eq(row.site_id),
            edits::actor_id.eq(actor),
            edits::action.eq(action),
            edits::revision.eq(row.revision),
            edits::previous.eq(&row.snapshot),
        ))
        .execute(conn)
        .await?;
    Ok(())
}
impl Database {
    pub async fn site_refresh_status(
        &self,
        session: &AuthenticatedSession,
        domain: &str,
    ) -> Result<Option<crate::directory::management::RefreshStatus>, Error> {
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                authorize_action(conn, session, false).await?;
                sites::table
                    .inner_join(details::table.on(details::site_id.eq(sites::id)))
                    .left_join(jobs::table.on(jobs::id.nullable().eq(details::refresh_job_id)))
                    .filter(sites::domain.eq(domain))
                    .filter(details::owner_id.eq(session.member.id))
                    .select((
                        jobs::state.nullable(),
                        jobs::last_error.nullable().is_not_null(),
                        details::refresh_requested_at,
                    ))
                    .first::<RefreshRow>(conn)
                    .await
                    .optional()?
                    .ok_or(Error::NotOwned)?
                    .status()
            })
            .await
    }
    pub async fn request_site_refresh(
        &self,
        session: &AuthenticatedSession,
        domain: &str,
    ) -> Result<(), Error> {
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                authorize_action(conn, session, true).await?;
                let row = locked_site(conn, domain).await?;
                if row.owner_id != Some(session.member.id) {
                    return Err(Error::NotOwned);
                }
                queue_refresh(conn, row.site_id).await
            })
            .await
    }
    pub async fn owned_sites(
        &self,
        session: &AuthenticatedSession,
        page: u32,
    ) -> Result<OwnedPage, Error> {
        if page > 10_000 {
            return Err(Error::NotOwned);
        }
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                authorize_action(conn, session, false).await?;
                let rows = sites::table
                    .inner_join(details::table.on(details::site_id.eq(sites::id)))
                    .left_join(jobs::table.on(jobs::id.nullable().eq(details::refresh_job_id)))
                    .filter(details::owner_id.eq(session.member.id))
                    .select((
                        sites::domain,
                        details::revision,
                        details::owner_method,
                        sites::is_force_hidden,
                        sites::is_closed,
                        text_or(sites::name, ""),
                        text_or(sites::description, ""),
                        text_or(details::rules, ""),
                        text_or(details::language, ""),
                        text_or(array_to_string(details::tags, ", ").nullable(), ""),
                        text_or(details::owner_comment, ""),
                        details::invite_only,
                        details::approval_required,
                        sites::is_hidden,
                        (
                            jobs::state.nullable(),
                            jobs::last_error.nullable().is_not_null(),
                            details::refresh_requested_at,
                        ),
                    ))
                    .order(sites::domain)
                    .limit(25)
                    .offset(i64::from(page) * 24)
                    .load::<OwnedRow>(conn)
                    .await?;
                let has_next = rows.len() > 24;
                Ok(OwnedPage {
                    sites: rows
                        .into_iter()
                        .take(24)
                        .map(OwnedRow::dto)
                        .collect::<Result<_, _>>()?,
                    has_next,
                    page,
                })
            })
            .await
    }
    pub(crate) async fn begin_owner_challenge(
        &self,
        session: &AuthenticatedSession,
        id: Uuid,
        domain: &str,
        hash: &[u8],
    ) -> Result<(), Error> {
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                authorize_action(conn, session, true).await?;
                // No unproved lookup that reveals whether this domain is hidden.
                clear_proof(conn, session.member.id, domain).await?;
                diesel::insert_into(owners::table)
                    .values((
                        owners::id.eq(id),
                        owners::member_id.eq(session.member.id),
                        owners::session_id.eq(session.id),
                        owners::domain.eq(domain),
                        owners::code_hash.eq(hash),
                    ))
                    .execute(conn)
                    .await?;
                Ok(())
            })
            .await
    }
    pub(crate) async fn pending_owner_challenge(
        &self,
        session: &AuthenticatedSession,
        id: Uuid,
        hash: &[u8],
    ) -> Result<String, Error> {
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                authorize_action(conn, session, true).await?;
                pending(conn, session, id, hash).await
            })
            .await
    }
    pub(crate) async fn claim_site_dns(
        &self,
        session: &AuthenticatedSession,
        proof: &VerifiedDns,
    ) -> Result<(), Error> {
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                authorize_action(conn, session, true).await?;
                let row = locked_site(conn, proof.domain()).await?;
                if pending(conn, session, proof.id(), proof.hash()).await? != proof.domain() {
                    return Err(Error::InvalidChallenge);
                }
                audit(conn, &row, session.member.id, "dns_claim").await?;
                // Phoenix priority: DNS control can replace an API or previous DNS owner.
                set_owner(conn, row.site_id, Some((session.member.id, "dns"))).await?;
                // Older in-flight proofs cannot immediately retake ownership.
                diesel::delete(owners::table.filter(owners::domain.eq(proof.domain())))
                    .execute(conn)
                    .await?;
                Ok(())
            })
            .await
    }
    pub async fn edit_owned_site(
        &self,
        session: &AuthenticatedSession,
        domain: &str,
        revision: i64,
        value: &ValidatedEdit,
    ) -> Result<(), Error> {
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                authorize_action(conn, session, true).await?;
                let row = locked_site(conn, domain).await?;
                if row.owner_id != Some(session.member.id) {
                    return Err(Error::NotOwned);
                }
                if row.revision != revision {
                    return Err(Error::Conflict);
                }
                audit(conn, &row, session.member.id, "edit").await?;
                let e = &value.edit;
                // Owner controls only their hiding flag. Moderation/closure/observations
                // are not writable DTO fields, including when the site is force-hidden.
                diesel::update(sites::table.find(row.site_id))
                    .set((
                        sites::name.eq((!e.name.is_empty()).then_some(&e.name)),
                        sites::description
                            .eq((!e.description.is_empty()).then_some(&e.description)),
                        sites::is_hidden.eq(e.hidden),
                        sites::updated_at.eq(diesel::dsl::now),
                    ))
                    .execute(conn)
                    .await?;
                diesel::update(details::table.find(row.site_id))
                    .set((
                        details::rules.eq((!e.rules.is_empty()).then_some(&e.rules)),
                        details::language.eq((!e.language.is_empty()).then_some(&e.language)),
                        details::tags.eq(&value.tags),
                        details::owner_comment
                            .eq((!e.owner_comment.is_empty()).then_some(&e.owner_comment)),
                        details::invite_only.eq(e.invite_only),
                        details::approval_required.eq(e.approval_required),
                        details::revision.eq(details::revision + 1),
                        details::updated_at.eq(now),
                    ))
                    .execute(conn)
                    .await?;
                Ok(())
            })
            .await
    }
    pub async fn resign_site(
        &self,
        session: &AuthenticatedSession,
        domain: &str,
        revision: i64,
    ) -> Result<(), Error> {
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                authorize_action(conn, session, true).await?;
                let row = locked_site(conn, domain).await?;
                if row.owner_id != Some(session.member.id) {
                    return Err(Error::NotOwned);
                }
                if row.revision != revision {
                    return Err(Error::Conflict);
                }
                audit(conn, &row, session.member.id, "resign").await?;
                set_owner(conn, row.site_id, None).await?;
                clear_proof(conn, session.member.id, domain).await?;
                Ok(())
            })
            .await
    }
}

#[cfg(test)]
mod tests;

/// Caller holds the site/detail lock. Never lock existing jobs here: worker
/// completion uses job -> site. Owners and administrators share this limit.
async fn queue_refresh(conn: &mut AsyncPgConnection, site_id: Uuid) -> Result<(), Error> {
    let job_id = Uuid::new_v4();
    let cutoff = now.into_sql::<Timestamptz>() - 1.hour();
    let reserved = diesel::update(
        details::table.find(site_id).filter(
            details::refresh_requested_at
                .is_null()
                .or(details::refresh_requested_at.le(cutoff.nullable())),
        ),
    )
    .set(details::refresh_requested_at.eq(now.into_sql::<Timestamptz>().nullable()))
    .execute(conn)
    .await?;
    if reserved != 1 {
        return Err(Error::RefreshTooSoon);
    }
    diesel::insert_into(jobs::table)
        .values((
            jobs::id.eq(job_id),
            jobs::site_id.eq(site_id),
            jobs::scheduled_at.eq(super::clock_timestamp()),
            jobs::owner_requested.eq(true),
        ))
        .execute(conn)
        .await?;
    diesel::update(details::table.find(site_id))
        .set(details::refresh_job_id.eq(job_id))
        .execute(conn)
        .await?;
    Ok(())
}
