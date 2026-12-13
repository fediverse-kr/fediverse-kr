//! Administrator -> site -> detail. Share owner revisions and manual queue;
//! never overwrite editorial fields while changing unrelated moderation flags.
use super::super::schema::{
    community_comments as comments, community_reports as reports,
    directory_health_checks as health, directory_observations as obs, legacy_health_checks,
    legacy_sites, member_users as users, moderation_events as events,
};
use super::super::{char_length, left_text, lower, revision_or_zero, strpos, text_or};
use super::{
    details, edits, jobs, locked_site, owners, queue_refresh, sites, Database, RefreshRow,
};
use crate::{
    backend::{
        auth::AuthenticatedSession,
        db::{
            media_cleanup,
            moderation::{authorize, gate},
        },
        moderation::{self as policy, Error},
        site_management,
        site_moderation::{self as domain, Command, DeleteCommand},
    },
    moderation::sites::{
        Action, Change, DeleteImpact, DeleteRequest, Event, History, Request, Site, SitePage,
    },
};
#[cfg(test)]
use diesel::sql_types::{Array, Text};
use diesel::{
    dsl::{array_to_string, now},
    prelude::*,
};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

fn owner_error(e: site_management::Error) -> Error {
    match e {
        site_management::Error::Auth(e) => Error::Auth(e),
        site_management::Error::NotOwned => Error::Missing,
        site_management::Error::Conflict => Error::Conflict,
        site_management::Error::RefreshTooSoon => Error::RefreshTooSoon,
        _ => Error::Unavailable,
    }
}
#[cfg(test)]
#[derive(QueryableByName)]
struct JsonRow {
    #[diesel(sql_type=Text)]
    value: String,
}
#[cfg(test)]
fn dto<T: serde::de::DeserializeOwned>(row: JsonRow) -> Result<T, Error> {
    serde_json::from_str(&row.value).map_err(|_| Error::Unavailable)
}
#[derive(Queryable)]
struct SiteRow {
    id: Uuid,
    domain: String,
    name: String,
    revision: i64,
    hidden: bool,
    force_hidden: bool,
    closed: bool,
    invite_only: Option<bool>,
    tags: String,
    tags_truncated: bool,
    software: Option<String>,
    users: Option<i64>,
    owner_name: Option<String>,
    refresh: RefreshRow,
}
impl SiteRow {
    fn into_site(self) -> Result<Site, Error> {
        Ok(Site {
            id: self.id.to_string(),
            domain: self.domain,
            name: self.name,
            revision: self.revision,
            hidden: self.hidden,
            force_hidden: self.force_hidden,
            closed: self.closed,
            invite_only: self.invite_only,
            tags: self.tags,
            tags_truncated: self.tags_truncated,
            software: self.software,
            users: self.users,
            owner_name: self.owner_name,
            refresh: self.refresh.status().map_err(owner_error)?,
        })
    }
}

enum Selection<'a> {
    One(Uuid),
    Page {
        query: &'a str,
        status: domain::Visibility,
        order: domain::Order,
        page: u32,
    },
}
async fn select_sites(
    conn: &mut AsyncPgConnection,
    selection: Selection<'_>,
) -> Result<Vec<SiteRow>, Error> {
    use domain::{Order, Visibility};
    let tags = text_or(
        array_to_string(details::tags.nullable(), ", ").nullable(),
        "",
    );
    let name = text_or(
        sites::name,
        text_or(obs::observed_name.nullable(), sites::domain),
    );
    let mut rows = sites::table
        .left_join(details::table.on(details::site_id.eq(sites::id)))
        .left_join(users::table.on(users::id.nullable().eq(details::owner_id.nullable())))
        .left_join(obs::table.on(obs::site_id.eq(sites::id)))
        .left_join(jobs::table.on(jobs::id.nullable().eq(details::refresh_job_id.nullable())))
        .select((
            sites::id,
            sites::domain,
            left_text(name, 200),
            revision_or_zero(details::revision.nullable(), 0_i64),
            sites::is_hidden,
            sites::is_force_hidden,
            sites::is_closed,
            details::invite_only.nullable(),
            left_text(tags, 600),
            char_length(tags).gt(600),
            left_text(obs::software.assume_not_null(), 100).nullable(),
            obs::user_count.nullable(),
            left_text(users::display_name, 80).nullable(),
            (
                jobs::state.nullable(),
                jobs::last_error.nullable().is_not_null(),
                details::refresh_requested_at.nullable(),
            ),
        ))
        .into_boxed::<diesel::pg::Pg>();
    match selection {
        Selection::One(id) => rows = rows.filter(sites::id.eq(id)).limit(1),
        Selection::Page {
            query,
            status,
            order,
            page,
        } => {
            if !query.is_empty() {
                // Search full names, not the display projection. % and _ are literal.
                rows = rows.filter(
                    strpos(lower(sites::domain), lower(query)).gt(0).or(strpos(
                        lower(name),
                        lower(query),
                    )
                    .gt(0)),
                );
            }
            rows = match status {
                Visibility::All => rows,
                Visibility::Visible => rows
                    .filter(sites::is_hidden.eq(false))
                    .filter(sites::is_force_hidden.eq(false)),
                Visibility::Hidden => rows.filter(sites::is_hidden),
                Visibility::ForceHidden => rows.filter(sites::is_force_hidden),
                Visibility::Closed => rows.filter(sites::is_closed),
            };
            rows = match order {
                Order::Domain => rows.order((sites::domain, sites::id)),
                Order::Recent => rows.order((sites::created_at.desc(), sites::id.desc())),
                Order::Users => rows.order((
                    obs::user_count.nullable().desc().nulls_last(),
                    sites::domain,
                    sites::id,
                )),
            };
            rows = rows.limit(25).offset(i64::from(page) * 24);
        }
    }
    Ok(rows.load(conn).await?)
}
async fn detail(conn: &mut AsyncPgConnection, id: Uuid) -> Result<Site, Error> {
    select_sites(conn, Selection::One(id))
        .await?
        .pop()
        .ok_or(Error::Missing)?
        .into_site()
}

#[derive(Queryable)]
struct HistoryRow {
    id: Uuid,
    revision: i64,
    actor_name: Option<String>,
    note: Option<String>,
    change: Option<serde_json::Value>,
    created_at: chrono::DateTime<chrono::Utc>,
}
impl HistoryRow {
    fn into_event(self) -> Result<Event, Error> {
        Ok(Event {
            id: self.id.to_string(),
            revision: self.revision,
            actor_name: self.actor_name,
            note: self.note.ok_or(Error::Unavailable)?,
            change: serde_json::from_value(self.change.ok_or(Error::Unavailable)?)
                .map_err(|_| Error::Unavailable)?,
            created_at: self.created_at.to_rfc3339(),
        })
    }
}
fn label(value: Option<bool>) -> String {
    match value {
        Some(true) => "켜짐",
        Some(false) => "꺼짐",
        None => "미확인",
    }
    .into()
}
fn change(field: &str, before: String, after: String) -> Change {
    let truncated = before.chars().count() > 600 || after.chars().count() > 600;
    Change {
        field: field.into(),
        before: before.chars().take(600).collect(),
        after: after.chars().take(600).collect(),
        truncated,
    }
}

async fn delete_impact(conn: &mut AsyncPgConnection, id: Uuid) -> Result<DeleteImpact, Error> {
    let site = detail(conn, id).await?;
    let target_comments = comments::table.filter(comments::server_id.eq(id));
    let comments = target_comments.count().get_result(conn).await?;
    let reports = reports::table
        .filter(reports::comment_id.eq_any(target_comments.select(comments::id.nullable())))
        .count()
        .get_result(conn)
        .await?;
    // The runtime health projection already includes imported health samples.
    // Counting legacy_health_checks as well would double-count imported rows.
    let health_checks = health::table
        .filter(health::site_id.eq(id))
        .count()
        .get_result(conn)
        .await?;
    Ok(DeleteImpact {
        site,
        comments,
        reports,
        health_checks,
    })
}

async fn deletion_audit(
    conn: &mut AsyncPgConnection,
    actor: Uuid,
    id: Uuid,
    revision: i64,
    comments: i64,
    reports: i64,
    health_checks: i64,
    note: &str,
) -> Result<(), Error> {
    // moderation_events intentionally has no target FK. Keep only stable IDs and
    // bounded counts here; site snapshots and comment bodies must not outlive a
    // physical deletion through this audit record.
    let before = format!("site={id};rev={revision}");
    let after = format!("deleted;c={comments};r={reports};h={health_checks}");
    diesel::insert_into(events::table)
        .values((
            events::id.eq(Uuid::new_v4()),
            events::actor_id.eq(actor),
            events::target_kind.eq("site"),
            events::target_id.eq(id),
            events::action.eq("delete_site"),
            events::before_state.eq(before),
            events::after_state.eq(after),
            events::note.eq(note),
        ))
        .execute(conn)
        .await?;
    Ok(())
}
impl Database {
    pub async fn moderation_sites(
        &self,
        s: &AuthenticatedSession,
        query: &str,
        status: &str,
        sort: &str,
        page: u32,
    ) -> Result<SitePage, Error> {
        policy::page(page)?;
        let query = domain::query(query)?;
        let status = domain::filter(status)?;
        let order = domain::order(sort)?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                authorize(conn, s, false).await?;
                let rows = select_sites(
                    conn,
                    Selection::Page {
                        query: &query,
                        status,
                        order,
                        page,
                    },
                )
                .await?;
                Ok(SitePage {
                    has_next: rows.len() > 24,
                    page,
                    sites: rows
                        .into_iter()
                        .take(24)
                        .map(SiteRow::into_site)
                        .collect::<Result<_, _>>()?,
                })
            })
            .await
    }
    pub async fn moderation_site(&self, s: &AuthenticatedSession, id: Uuid) -> Result<Site, Error> {
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                authorize(conn, s, false).await?;
                detail(conn, id).await
            })
            .await
    }
    pub async fn moderation_site_delete_impact(
        &self,
        s: &AuthenticatedSession,
        id: Uuid,
    ) -> Result<DeleteImpact, Error> {
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                authorize(conn, s, false).await?;
                delete_impact(conn, id).await
            })
            .await
    }
    pub async fn delete_moderated_site(
        &self,
        s: &AuthenticatedSession,
        request: DeleteRequest,
    ) -> Result<(), Error> {
        let command = DeleteCommand::try_from(request)?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                gate(conn).await?;
                authorize(conn, s, true).await?;
                // This takes the established site -> detail lock. It conflicts
                // with community writers' FOR SHARE site lock before any comment
                // rows are detached.
                let row = locked_site(conn, &command.domain)
                    .await
                    .map_err(owner_error)?;
                if row.site_id != command.id || row.revision != command.revision {
                    return Err(Error::Conflict);
                }

                let impact = delete_impact(conn, command.id).await?;
                let favicon_keys = legacy_sites::table
                    .find(command.id)
                    .filter(legacy_sites::favicon_key.like("favicons/%"))
                    .select(legacy_sites::favicon_key.assume_not_null())
                    .load::<String>(conn)
                    .await?;

                // Old imported data can contain a reply on another site whose
                // parent is a comment being removed. Preserve that unrelated
                // reply as a root instead of cascading it or failing deferred FK
                // validation at commit.
                let removed_comments = diesel::alias!(comments as removed_comments);
                let parent_ids = removed_comments
                    .filter(removed_comments.field(comments::server_id).eq(command.id))
                    .select(removed_comments.field(comments::id).nullable());
                diesel::update(
                    comments::table
                        .filter(comments::server_id.ne(command.id))
                        .filter(comments::parent_id.eq_any(parent_ids)),
                )
                .set(comments::parent_id.eq(None::<Uuid>))
                .execute(conn)
                .await?;
                // Reports and their existing evidence remain. Only their link to
                // a physically removed comment is cleared.
                let target_comments = comments::table.filter(comments::server_id.eq(command.id));
                diesel::update(reports::table.filter(
                    reports::comment_id.eq_any(target_comments.select(comments::id.nullable())),
                ))
                .set(reports::comment_id.eq(None::<Uuid>))
                .execute(conn)
                .await?;
                diesel::delete(target_comments).execute(conn).await?;
                // These are runtime projections, not the source archive/export.
                // Delete their exact target rows before the deferred legacy FKs
                // can block the directory-site removal.
                diesel::delete(
                    legacy_health_checks::table
                        .filter(legacy_health_checks::server_id.eq(command.id)),
                )
                .execute(conn)
                .await?;
                diesel::delete(legacy_sites::table.find(command.id))
                    .execute(conn)
                    .await?;
                // A challenge has no site FK; remove only this deleted domain so
                // an old proof cannot claim a later same-domain registration.
                diesel::delete(owners::table.filter(owners::domain.eq(&command.domain)))
                    .execute(conn)
                    .await?;
                media_cleanup::retire_keys(conn, &favicon_keys)
                    .await
                    .map_err(|_| Error::Unavailable)?;
                let removed = diesel::delete(sites::table.find(command.id))
                    .execute(conn)
                    .await?;
                if removed != 1 {
                    return Err(Error::Missing);
                }
                deletion_audit(
                    conn,
                    s.member.id,
                    command.id,
                    command.revision,
                    impact.comments,
                    impact.reports,
                    impact.health_checks,
                    &command.note,
                )
                .await?;
                Ok(())
            })
            .await
    }
    pub async fn moderate_site(&self, s: &AuthenticatedSession, r: Request) -> Result<Site, Error> {
        let c = Command::try_from(r)?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                gate(conn).await?;
                authorize(conn, s, true).await?;
                let domain = sites::table
                    .find(c.id)
                    .select(sites::domain)
                    .first::<String>(conn)
                    .await
                    .optional()?
                    .ok_or(Error::Missing)?;
                let row = locked_site(conn, &domain).await.map_err(owner_error)?;
                if row.site_id != c.id {
                    return Err(Error::Missing);
                }
                if row.revision != c.revision {
                    return Err(Error::Conflict);
                }
                // Joined display strings are lossy: ["a, b"] is not ["a", "b"].
                // Compare the retained array, preserving NULL for an empty no-op.
                let old_tags: Vec<String> = if matches!(c.action, Action::Tags(_)) {
                    let snapshot = &row.snapshot;
                    serde_json::from_value::<Option<Vec<String>>>(
                        snapshot["details"]["tags"].clone(),
                    )
                    .map_err(|_| Error::Unavailable)?
                    .unwrap_or_default()
                } else {
                    Vec::new()
                };
                let changes = match &c.action {
                    Action::Hidden(value) => {
                        change("일반 숨김", label(Some(row.hidden)), label(Some(*value)))
                    }
                    Action::ForceHidden(value) => change(
                        "강제 숨김",
                        label(Some(row.force_hidden)),
                        label(Some(*value)),
                    ),
                    Action::Closed(value) => {
                        change("운영 종료", label(Some(row.closed)), label(Some(*value)))
                    }
                    Action::InviteOnly(value) => {
                        change("초대제", label(row.invite_only), label(*value))
                    }
                    Action::Tags(_) => {
                        let tags = c.tags.as_ref().ok_or(Error::Invalid)?;
                        change(
                            "태그",
                            format!("{}개: {}", old_tags.len(), old_tags.join(", ")),
                            format!("{}개: {}", tags.len(), tags.join(", ")),
                        )
                    }
                    Action::Refresh => change(
                        "수집 요청",
                        "이전 상태 유지".into(),
                        "작업 큐에 요청".into(),
                    ),
                };
                // A no-op does not manufacture a revision or audit entry. It still
                // requires current authority, freshness and matching revision.
                let unchanged = match &c.action {
                    Action::Tags(_) => old_tags == *c.tags.as_ref().ok_or(Error::Invalid)?,
                    Action::Refresh => false,
                    _ => changes.before == changes.after,
                };
                if unchanged {
                    return detail(conn, c.id).await;
                }
                match c.action {
                    Action::Hidden(value) => {
                        diesel::update(sites::table.find(c.id))
                            .set((sites::is_hidden.eq(value), sites::updated_at.eq(now)))
                            .execute(conn)
                            .await?;
                    }
                    Action::ForceHidden(value) => {
                        diesel::update(sites::table.find(c.id))
                            .set((sites::is_force_hidden.eq(value), sites::updated_at.eq(now)))
                            .execute(conn)
                            .await?;
                    }
                    Action::Closed(value) => {
                        diesel::update(sites::table.find(c.id))
                            .set((sites::is_closed.eq(value), sites::updated_at.eq(now)))
                            .execute(conn)
                            .await?;
                    }
                    Action::InviteOnly(value) => {
                        diesel::update(details::table.find(c.id))
                            .set(details::invite_only.eq(value))
                            .execute(conn)
                            .await?;
                    }
                    Action::Tags(_) => {
                        diesel::update(details::table.find(c.id))
                            .set(details::tags.eq(c.tags.as_ref().ok_or(Error::Invalid)?))
                            .execute(conn)
                            .await?;
                    }
                    Action::Refresh => queue_refresh(conn, c.id).await.map_err(owner_error)?,
                }
                let action = if matches!(c.action, Action::Refresh) {
                    "admin_refresh"
                } else {
                    "admin_edit"
                };
                diesel::insert_into(edits::table)
                    .values((
                        edits::id.eq(Uuid::new_v4()),
                        edits::site_id.eq(c.id),
                        edits::actor_id.eq(s.member.id),
                        edits::action.eq(action),
                        edits::revision.eq(row.revision),
                        edits::previous.eq(&row.snapshot),
                        edits::admin_note.eq(&c.note),
                        edits::admin_change
                            .eq(serde_json::to_value(&changes).map_err(|_| Error::Unavailable)?),
                    ))
                    .execute(conn)
                    .await?;
                diesel::update(details::table.find(c.id))
                    .set((
                        details::revision.eq(details::revision + 1),
                        details::updated_at.eq(now),
                    ))
                    .execute(conn)
                    .await?;
                detail(conn, c.id).await
            })
            .await
    }
    pub async fn moderation_site_history(
        &self,
        s: &AuthenticatedSession,
        id: Uuid,
        page: u32,
    ) -> Result<History, Error> {
        policy::page(page)?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                authorize(conn, s, false).await?;
                detail(conn, id).await?;
                let rows = edits::table
                    .left_join(users::table.on(users::id.nullable().eq(edits::actor_id)))
                    .filter(edits::site_id.eq(id))
                    .filter(edits::action.eq_any(["admin_edit", "admin_refresh"]))
                    .order(edits::revision.desc())
                    .limit(21)
                    .offset(i64::from(page) * 20)
                    .select((
                        edits::id,
                        edits::revision + 1_i64,
                        left_text(users::display_name, 80).nullable(),
                        edits::admin_note,
                        edits::admin_change,
                        edits::created_at,
                    ))
                    .load::<HistoryRow>(conn)
                    .await?;
                Ok(History {
                    page,
                    has_next: rows.len() > 20,
                    events: rows
                        .into_iter()
                        .take(20)
                        .map(HistoryRow::into_event)
                        .collect::<Result<_, _>>()?,
                })
            })
            .await
    }
}
#[cfg(test)]
mod tests;
