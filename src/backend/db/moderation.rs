//! Private moderation repository. Mutation lock order: moderation gate ->
//! acting member/session -> optional non-admin target member -> site -> comment
//! -> report. Other community/lifecycle writers never acquire the gate.
use super::{
    char_length, clock_timestamp, greatest_utc, left_text,
    members::authorize_action,
    octet_length,
    schema::{
        community_comments as comments, community_report_evidence as evidence,
        community_reports as reports, directory_sites as sites, member_admin_roles as roles,
        member_legacy_claims as claims, member_link_challenges as challenges,
        member_linked_accounts as accounts, member_sessions as sessions, member_users as users,
        moderation_events as events,
    },
    text_or, Database,
};
use crate::{
    backend::{
        auth::AuthenticatedSession,
        moderation::{self as domain, Command, Error},
    },
    moderation::*,
};
use chrono::{DateTime, NaiveDateTime, Utc};
#[cfg(test)]
use diesel::sql_types::{Text, Uuid as SqlUuid};
use diesel::{
    dsl::{case_when, exists},
    pg::expression::extensions::IntervalDsl,
};
use diesel::{prelude::*, sql_types::Bool};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;
impl From<diesel::result::Error> for Error {
    fn from(_: diesel::result::Error) -> Self {
        Self::Unavailable
    }
}
#[cfg(test)]
#[derive(QueryableByName)]
struct Flag {
    #[diesel(sql_type=Bool)]
    value: bool,
}
pub(super) async fn gate(conn: &mut AsyncPgConnection) -> Result<(), Error> {
    diesel::select(super::pg_advisory_xact_lock(6810476213314_i64))
        .execute(conn)
        .await?;
    Ok(())
}
async fn is_admin(conn: &mut AsyncPgConnection, id: Uuid) -> Result<bool, Error> {
    Ok(diesel::select(exists(roles::table.find(id)))
        .get_result(conn)
        .await?)
}
pub(super) async fn authorize(
    conn: &mut AsyncPgConnection,
    s: &AuthenticatedSession,
    fresh: bool,
) -> Result<(), Error> {
    authorize_action(conn, s, fresh).await?;
    if !is_admin(conn, s.member.id).await? {
        return Err(Error::Forbidden);
    }
    Ok(())
}
fn revision(at: NaiveDateTime) -> String {
    at.format("%Y-%m-%dT%H:%M:%S%.6f").to_string()
}
#[derive(Queryable)]
struct ReportRow {
    id: Uuid,
    comment_id: Option<Uuid>,
    site_id: Option<Uuid>,
    domain: Option<String>,
    status: String,
    reason: String,
    reporter_name: Option<String>,
    excerpt: String,
    detail: String,
    detail_truncated: bool,
    admin_note: String,
    note_truncated: bool,
    resolver_name: Option<String>,
    resolved_at: Option<NaiveDateTime>,
    inserted_at: NaiveDateTime,
    updated_at: NaiveDateTime,
}
impl ReportRow {
    fn summary(&self) -> ReportSummary {
        ReportSummary {
            id: self.id.to_string(),
            status: self.status.clone(),
            reason: self.reason.clone(),
            domain: self.domain.clone(),
            reporter_name: self.reporter_name.clone(),
            excerpt: self.excerpt.clone(),
            created_at: self.inserted_at.and_utc().to_rfc3339(),
        }
    }
}
async fn report(conn: &mut AsyncPgConnection, id: Uuid, lock: bool) -> Result<ReportRow, Error> {
    // The outer relation is only the report. A locking lookup must not take
    // additional user, site or comment locks outside the mutation lock order.
    let reported = comments::id.nullable().eq(reports::comment_id);
    let comment = comments::table.filter(reported);
    let site = comment.select(comments::server_id).single_value();
    let domain = comments::table
        .inner_join(sites::table.on(sites::id.eq(comments::server_id)))
        .filter(reported)
        .select(sites::domain)
        .single_value();
    let excerpt = comment
        .select(left_text(comments::body, 180))
        .single_value();
    let reporter = users::table
        .filter(users::id.nullable().eq(reports::reporter_id))
        .select(left_text(users::display_name, 80))
        .single_value();
    let resolver = users::table
        .filter(users::id.nullable().eq(reports::resolved_by_id))
        .select(left_text(users::display_name, 80))
        .single_value();
    let detail = text_or(reports::detail, "");
    let note = text_or(reports::admin_note, "");
    let q = reports::table.find(id).select((
        reports::id,
        reports::comment_id,
        site,
        domain,
        reports::status,
        reports::reason,
        reporter,
        text_or(excerpt, ""),
        left_text(detail, 1000),
        char_length(detail).gt(1000),
        left_text(note, 1000),
        char_length(note).gt(1000),
        resolver,
        reports::resolved_at,
        reports::inserted_at,
        reports::updated_at,
    ));
    let row = if lock {
        q.for_update().first::<ReportRow>(conn).await
    } else {
        q.first::<ReportRow>(conn).await
    };
    row.optional()?.ok_or(Error::Missing)
}
#[derive(Queryable)]
struct CommentRow {
    id: Uuid,
    user_id: Option<Uuid>,
    author_name: Option<String>,
    banned: Option<bool>,
    author_updated_at: Option<NaiveDateTime>,
    admin: bool,
    body: String,
    deleted: bool,
    updated_at: NaiveDateTime,
}
async fn comment(conn: &mut AsyncPgConnection, id: Uuid, lock: bool) -> Result<CommentRow, Error> {
    let author = users::table.filter(users::id.nullable().eq(comments::user_id));
    let admin = exists(roles::table.filter(roles::member_id.nullable().eq(comments::user_id)));
    let q = comments::table
        .find(id)
        .filter(octet_length(comments::body).le(1_048_576))
        .select((
            comments::id,
            comments::user_id,
            author
                .select(left_text(users::display_name, 80))
                .single_value(),
            author.select(users::is_banned).single_value(),
            author
                .select(users::updated_at.at_time_zone("UTC"))
                .single_value(),
            admin,
            comments::body,
            comments::is_deleted
                .is_not_distinct_from(true)
                .or(comments::user_id.is_null()),
            comments::updated_at,
        ));
    let row = if lock {
        q.for_update().first::<CommentRow>(conn).await
    } else {
        q.first::<CommentRow>(conn).await
    };
    row.optional()?.ok_or(Error::Missing)
}
impl CommentRow {
    fn dto(self) -> ReportComment {
        ReportComment {
            id: self.id.to_string(),
            revision: revision(self.updated_at),
            body: self.body,
            author_id: self.user_id.map(|v| v.to_string()),
            author_name: self.author_name,
            author_banned: self.banned,
            author_revision: self.author_updated_at.map(revision),
            author_admin: self.admin,
            deleted: self.deleted,
        }
    }
}
#[derive(Queryable)]
struct EvidenceRow {
    body: String,
    author_name: String,
    comment_updated_at: NaiveDateTime,
}
async fn detail(conn: &mut AsyncPgConnection, id: Uuid) -> Result<ReportDetail, Error> {
    let r = report(conn, id, false).await?;
    let c = if let Some(id) = r.comment_id {
        Some(comment(conn, id, false).await?.dto())
    } else {
        None
    };
    let evidence = evidence::table
        .find(id)
        .select((
            evidence::body,
            super::left_text(evidence::author_name, 80),
            evidence::comment_updated_at,
        ))
        .first::<EvidenceRow>(conn)
        .await
        .optional()?;
    Ok(ReportDetail {
        summary: r.summary(),
        revision: revision(r.updated_at),
        detail: r.detail,
        detail_truncated: r.detail_truncated,
        admin_note: r.admin_note,
        note_truncated: r.note_truncated,
        resolver_name: r.resolver_name,
        resolved_at: r.resolved_at.map(|v| v.and_utc().to_rfc3339()),
        comment: c,
        evidence: evidence.map(|e| Evidence {
            body: e.body,
            author_name: e.author_name,
            saved_revision: revision(e.comment_updated_at),
        }),
    })
}
struct Audit<'a> {
    actor: Option<Uuid>,
    kind: &'a str,
    target: Uuid,
    report: Option<Uuid>,
    action: &'a str,
    before: &'a str,
    after: &'a str,
    note: &'a str,
}
async fn audit(conn: &mut AsyncPgConnection, e: Audit<'_>) -> Result<(), Error> {
    diesel::insert_into(events::table)
        .values((
            events::id.eq(Uuid::new_v4()),
            events::actor_id.eq(e.actor),
            events::target_kind.eq(e.kind),
            events::target_id.eq(e.target),
            events::report_id.eq(e.report),
            events::action.eq(e.action),
            events::before_state.eq(e.before),
            events::after_state.eq(e.after),
            events::note.eq(e.note),
        ))
        .execute(conn)
        .await?;
    Ok(())
}
impl Database {
    pub async fn moderation_access(&self, s: &AuthenticatedSession) -> Result<bool, Error> {
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                authorize_action(conn, s, false).await?;
                is_admin(conn, s.member.id).await
            })
            .await
    }
    /// Called only by the explicit CLI and test fixtures; not an HTTP method.
    pub async fn set_admin_role(&self, member: Uuid, grant: bool) -> Result<bool, Error> {
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                gate(conn).await?;
                let banned = users::table
                    .find(member)
                    .select(users::is_banned)
                    .for_update()
                    .first::<bool>(conn)
                    .await
                    .optional()?
                    .ok_or(Error::Missing)?;
                if grant && banned {
                    return Err(Error::Protected);
                }
                if is_admin(conn, member).await? == grant {
                    return Ok(false);
                }
                if grant {
                    diesel::insert_into(roles::table)
                        .values(roles::member_id.eq(member))
                        .execute(conn)
                        .await?;
                } else {
                    diesel::delete(roles::table.find(member))
                        .execute(conn)
                        .await?;
                }
                audit(
                    conn,
                    Audit {
                        actor: None,
                        kind: "admin_role",
                        target: member,
                        report: None,
                        action: if grant { "grant" } else { "revoke" },
                        before: if grant { "member" } else { "admin" },
                        after: if grant { "admin" } else { "member" },
                        note: "Explicit host administrator command",
                    },
                )
                .await?;
                Ok(true)
            })
            .await
    }
    pub async fn moderation_reports(
        &self,
        s: &AuthenticatedSession,
        status: &str,
        page: u32,
    ) -> Result<ReportPage, Error> {
        let status = domain::filter(status)?.to_owned();
        domain::page(page)?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                authorize(conn, s, false).await?;
                // A list never needs admin notes, resolutions or full report details.
                let mut query = reports::table
                    .left_join(comments::table.on(comments::id.nullable().eq(reports::comment_id)))
                    .left_join(sites::table.on(sites::id.eq(comments::server_id)))
                    .left_join(users::table.on(users::id.nullable().eq(reports::reporter_id)))
                    .select((
                        reports::id,
                        reports::status,
                        reports::reason,
                        sites::domain.nullable(),
                        left_text(users::display_name, 80).nullable(),
                        left_text(text_or(comments::body.nullable(), ""), 180),
                        reports::inserted_at,
                    ))
                    .order((reports::inserted_at.desc(), reports::id.desc()))
                    .limit(21)
                    .offset(i64::from(page) * 20)
                    .into_boxed();
                if status != "all" {
                    query = query.filter(reports::status.eq(status));
                }
                let mut rows = query
                    .load::<(
                        Uuid,
                        String,
                        String,
                        Option<String>,
                        Option<String>,
                        String,
                        NaiveDateTime,
                    )>(conn)
                    .await?;
                let has_next = rows.len() > 20;
                rows.truncate(20);
                let reports = rows
                    .into_iter()
                    .map(
                        |(id, status, reason, domain, reporter_name, excerpt, created)| {
                            ReportSummary {
                                id: id.to_string(),
                                status,
                                reason,
                                domain,
                                reporter_name,
                                excerpt,
                                created_at: created.and_utc().to_rfc3339(),
                            }
                        },
                    )
                    .collect();
                Ok(ReportPage {
                    reports,
                    page,
                    has_next,
                })
            })
            .await
    }
    pub async fn moderation_report(
        &self,
        s: &AuthenticatedSession,
        id: Uuid,
    ) -> Result<ReportDetail, Error> {
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .build_transaction()
            .repeatable_read()
            .run(async move |conn| {
                // A consistent read of current comment, original evidence and report.
                authorize(conn, s, false).await?;
                detail(conn, id).await
            })
            .await
    }
    pub async fn moderation_events(
        &self,
        s: &AuthenticatedSession,
        id: Uuid,
        page: u32,
    ) -> Result<EventPage, Error> {
        domain::page(page)?;
        #[derive(Queryable)]
        struct Row {
            id: Uuid,
            action: String,
            actor_name: Option<String>,
            before_state: String,
            after_state: String,
            note: String,
            created_at: DateTime<Utc>,
        }
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                authorize(conn, s, false).await?;
                report(conn, id, false).await?;
                let mut rows = events::table
                    .left_join(users::table.on(users::id.nullable().eq(events::actor_id)))
                    .filter(events::report_id.eq(id))
                    .order((events::created_at.desc(), events::id.desc()))
                    .limit(21)
                    .offset(i64::from(page) * 20)
                    .select((
                        events::id,
                        events::action,
                        left_text(users::display_name, 80).nullable(),
                        events::before_state,
                        events::after_state,
                        events::note,
                        events::created_at,
                    ))
                    .load::<Row>(conn)
                    .await?;
                let has_next = rows.len() > 20;
                rows.truncate(20);
                Ok(EventPage {
                    page,
                    has_next,
                    events: rows
                        .into_iter()
                        .map(|r| Event {
                            id: r.id.to_string(),
                            action: r.action,
                            actor_name: r.actor_name,
                            before: r.before_state,
                            after: r.after_state,
                            note: r.note,
                            created_at: r.created_at.to_rfc3339(),
                        })
                        .collect(),
                })
            })
            .await
    }
    pub async fn moderate_report(
        &self,
        s: &AuthenticatedSession,
        request: ActionRequest,
    ) -> Result<ReportDetail, Error> {
        let cmd = Command::try_from(request)?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        let (result, notify) = (&mut *conn)
            .transaction(async move |conn| {
                gate(conn).await?;
                authorize(conn, s, true).await?;
                let initial = report(conn, cmd.report, false).await?;
                let member_action = matches!(cmd.action, Action::Ban | Action::Unban);
                if member_action {
                    let target = cmd.author.ok_or(Error::Conflict)?;
                    if target == s.member.id || is_admin(conn, target).await? {
                        return Err(Error::Protected);
                    }
                    let (banned, updated_at) = users::table
                        .find(target)
                        .select((users::is_banned, users::updated_at.at_time_zone("UTC")))
                        .for_update()
                        .first::<(bool, NaiveDateTime)>(conn)
                        .await
                        .optional()?
                        .ok_or(Error::Conflict)?;
                    if Some(banned) != cmd.banned || Some(updated_at) != cmd.author_revision {
                        return Err(Error::Conflict);
                    }
                }
                if let Some(site) = initial.site_id {
                    sites::table
                        .find(site)
                        .select(sites::id)
                        .for_share()
                        .first::<Uuid>(conn)
                        .await
                        .optional()?
                        .ok_or(Error::Missing)?;
                }
                let c = if let Some(id) = initial.comment_id {
                    Some(comment(conn, id, true).await?)
                } else {
                    None
                };
                let r = report(conn, cmd.report, true).await?;
                if r.updated_at != cmd.revision
                    || r.comment_id != initial.comment_id
                    || r.site_id != initial.site_id
                    || c.as_ref().map(|c| c.updated_at) != cmd.comment_revision
                {
                    return Err(Error::Conflict);
                }
                let mut notify = None;
                let (kind, target, before, after) = match cmd.action {
                    Action::Resolve | Action::Dismiss | Action::Reopen => {
                        let next = match cmd.action {
                            Action::Resolve => "resolved",
                            Action::Dismiss => "dismissed",
                            _ => "pending",
                        };
                        if r.status == next {
                            return Err(Error::Conflict);
                        }
                        let resolved = next != "pending";
                        let resolved_at = case_when(
                            resolved.into_sql::<Bool>(),
                            clock_timestamp().at_time_zone("UTC"),
                        );
                        diesel::update(reports::table.find(cmd.report))
                            .set((
                                reports::status.eq(next),
                                reports::admin_note.eq(&cmd.note),
                                reports::resolved_by_id.eq(resolved.then_some(s.member.id)),
                                reports::resolved_at.eq(resolved_at),
                                reports::updated_at.eq(greatest_utc(
                                    clock_timestamp().at_time_zone("UTC"),
                                    reports::updated_at + 1.microsecond(),
                                )),
                            ))
                            .execute(conn)
                            .await?;
                        ("report", cmd.report, r.status, next.to_owned())
                    }
                    Action::DeleteComment => {
                        let c = c.as_ref().ok_or(Error::Missing)?;
                        if c.deleted {
                            return Err(Error::Conflict);
                        }
                        diesel::update(comments::table.find(c.id))
                            .set((
                                comments::is_deleted.eq(true),
                                comments::updated_at.eq(greatest_utc(
                                    clock_timestamp().at_time_zone("UTC"),
                                    comments::updated_at + 1.microsecond(),
                                )),
                            ))
                            .execute(conn)
                            .await?;
                        notify = r.site_id;
                        ("comment", c.id, "visible".into(), "deleted".into())
                    }
                    Action::Ban | Action::Unban => {
                        let c = c.as_ref().ok_or(Error::Missing)?;
                        let next = cmd.action == Action::Ban;
                        if c.user_id != cmd.author
                            || c.banned != cmd.banned
                            || c.banned == Some(next)
                        {
                            return Err(Error::Conflict);
                        }
                        let target = c.user_id.ok_or(Error::Conflict)?;
                        diesel::update(users::table.find(target))
                            .set((
                                users::is_banned.eq(next),
                                users::updated_at.eq(super::greatest_instant(
                                    clock_timestamp(),
                                    users::updated_at + 1.microsecond(),
                                )),
                            ))
                            .execute(conn)
                            .await?;
                        if next {
                            let linked = accounts::table.filter(accounts::member_id.eq(target));
                            let legacy = claims::table.filter(claims::member_id.eq(target));
                            diesel::delete(
                                challenges::table.filter(
                                    challenges::member_id
                                        .eq(target)
                                        .or(challenges::actor_url
                                            .eq_any(linked.select(accounts::actor_url)))
                                        .or(challenges::actor_url
                                            .nullable()
                                            .eq_any(legacy.select(claims::actor_url)))
                                        .or(super::lower(challenges::handle)
                                            .eq_any(legacy.select(claims::handle))),
                                ),
                            )
                            .execute(conn)
                            .await?;
                            diesel::delete(sessions::table.filter(sessions::member_id.eq(target)))
                                .execute(conn)
                                .await?;
                        }
                        (
                            "member",
                            target,
                            if next { "active" } else { "banned" }.into(),
                            if next { "banned" } else { "active" }.into(),
                        )
                    }
                };
                audit(
                    conn,
                    Audit {
                        actor: Some(s.member.id),
                        kind,
                        target,
                        report: Some(cmd.report),
                        action: cmd.action.key(),
                        before: &before,
                        after: &after,
                        note: &cmd.note,
                    },
                )
                .await?;
                Ok::<_, Error>((detail(conn, cmd.report).await?, notify))
            })
            .await?;
        if let Some(site) = notify {
            crate::backend::community::changes::notify(site)
        }
        Ok(result)
    }
}
#[cfg(test)]
mod tests;
