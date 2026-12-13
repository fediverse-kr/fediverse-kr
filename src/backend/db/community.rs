//! member -> session -> site -> comment locks; public reads have no identities.
use super::{
    char_length, clock_timestamp, greatest_utc, left_text,
    members::authorize_action,
    octet_length,
    schema::{
        community_comments as comments, community_report_evidence as evidence,
        community_reports as reports, directory_sites as sites, member_users as users,
    },
    text_or, Database,
};
use crate::{
    backend::{
        auth::AuthenticatedSession,
        community::{self as domain, Error},
    },
    community::{Access, Comment, Permission, Reason, ReplyPage, Thread, ThreadPage},
};
use chrono::NaiveDateTime;
use diesel::{
    dsl::{exists, now},
    pg::expression::extensions::IntervalDsl,
    sql_types::Timestamptz,
};
use diesel::{
    prelude::*,
    sql_types::{Bool, Text},
};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;
mod personal;
#[cfg(test)]
use diesel::sql_types::Uuid as SqlUuid;
impl From<diesel::result::Error> for Error {
    fn from(_: diesel::result::Error) -> Self {
        Self::Unavailable
    }
}
#[cfg(test)]
#[derive(QueryableByName)]
struct Id {
    #[diesel(sql_type=SqlUuid)]
    id: Uuid,
}
#[cfg(test)]
#[derive(QueryableByName)]
struct Flag {
    #[diesel(sql_type=Bool)]
    value: bool,
}
#[derive(Queryable)]
struct PublicRow {
    id: Uuid,
    parent_id: Option<Uuid>,
    author_name: String,
    body: String,
    deleted: bool,
    truncated: bool,
    inserted_at: NaiveDateTime,
    updated_at: NaiveDateTime,
    reply_count: i64,
    preview_ids: Vec<Uuid>,
}
impl PublicRow {
    fn dto(&self) -> Comment {
        Comment {
            id: self.id.to_string(),
            parent_id: self.parent_id.map(|id| id.to_string()),
            author_name: self.author_name.clone(),
            body: self.body.clone(),
            deleted: self.deleted,
            truncated: self.truncated,
            created_at: self.inserted_at.and_utc().to_rfc3339(),
            updated_at: self.updated_at.and_utc().to_rfc3339(),
            revision: self.updated_at.format("%Y-%m-%dT%H:%M:%S%.6f").to_string(),
        }
    }
}
// Scope every branch to this site. The child subqueries never lock authors or
// expose a deleted author's profile. Only the root list needs reply counts.
enum PublicSelection<'a> {
    One(Uuid),
    Roots(u32),
    Replies(Uuid, u32),
    Preview(&'a [Uuid]),
}
async fn public_rows(
    conn: &mut AsyncPgConnection,
    site: Uuid,
    selection: PublicSelection<'_>,
) -> Result<Vec<PublicRow>, Error> {
    use diesel::dsl::{case_when, not};
    let deleted = comments::is_deleted
        .is_not_distinct_from(true)
        .or(comments::user_id.is_null());
    let author = users::table
        .filter(users::id.nullable().eq(comments::user_id))
        .select(users::display_name)
        .single_value();
    let child = diesel::alias!(comments as child);
    let count = child
        .filter(child.field(comments::server_id).eq(site))
        .filter(child.field(comments::parent_id).eq(comments::id.nullable()))
        .count()
        .single_value()
        .assume_not_null();
    // A bounded index scan per root, not one correlated scan per reply.
    let first_three = child
        .filter(child.field(comments::server_id).eq(site))
        .filter(child.field(comments::parent_id).eq(comments::id.nullable()))
        .order(child.fields((comments::inserted_at, comments::id)))
        .select(child.field(comments::id))
        .limit(3);
    let with_counts = matches!(selection, PublicSelection::Roots(_));
    let query = comments::table
        .filter(comments::server_id.eq(site))
        .select((
            comments::id,
            comments::parent_id,
            case_when(deleted, "".into_sql::<Text>())
                .otherwise(left_text(text_or(author, "회원"), 80)),
            case_when(deleted, "".into_sql::<Text>()).otherwise(left_text(comments::body, 2000)),
            deleted,
            not(deleted).and(char_length(comments::body).gt(2000)),
            comments::inserted_at,
            comments::updated_at,
            case_when(with_counts.into_sql::<Bool>(), count).otherwise(0_i64),
            case_when(
                with_counts.into_sql::<Bool>(),
                diesel::dsl::array(first_three),
            )
            .otherwise(Vec::<Uuid>::new()),
        ))
        .into_boxed::<diesel::pg::Pg>();
    let query = match selection {
        PublicSelection::One(id) => query.filter(comments::id.eq(id)),
        PublicSelection::Roots(page) => query
            .filter(comments::parent_id.is_null())
            .order((comments::inserted_at.desc(), comments::id.desc()))
            .limit(21)
            .offset(i64::from(page) * 20),
        PublicSelection::Replies(parent, page) => query
            .filter(comments::parent_id.eq(parent))
            .order((comments::inserted_at, comments::id))
            .limit(21)
            .offset(i64::from(page) * 20),
        PublicSelection::Preview(ids) => query
            .filter(comments::id.eq_any(ids))
            .order((comments::inserted_at, comments::id)),
    };
    Ok(query.load(conn).await?)
}

async fn site(conn: &mut AsyncPgConnection, domain: &str, lock: bool) -> Result<Uuid, Error> {
    let visible = sites::table
        .filter(sites::domain.eq(domain))
        .filter(sites::is_hidden.eq(false))
        .filter(sites::is_force_hidden.eq(false))
        .select(sites::id);
    let result = if lock {
        visible.for_share().first::<Uuid>(conn).await
    } else {
        visible.first::<Uuid>(conn).await
    };
    result.optional()?.ok_or(Error::Missing)
}
async fn comment(conn: &mut AsyncPgConnection, site: Uuid, id: Uuid) -> Result<Comment, Error> {
    public_rows(conn, site, PublicSelection::One(id))
        .await?
        .pop()
        .map(|r| r.dto())
        .ok_or(Error::Missing)
}
#[derive(Queryable)]
struct Locked {
    user_id: Option<Uuid>,
    parent_id: Option<Uuid>,
    body: String,
    author_name: String,
    deleted: bool,
    editable: bool,
    updated_at: NaiveDateTime,
}
async fn locked(conn: &mut AsyncPgConnection, site: Uuid, id: Uuid) -> Result<Locked, Error> {
    // Scalar subquery keeps the lock on the comment alone (FOR UPDATE OF c).
    let author = users::table
        .filter(users::id.nullable().eq(comments::user_id))
        .select(users::display_name)
        .single_value();
    comments::table
        .find(id)
        .filter(comments::server_id.eq(site))
        .filter(octet_length(comments::body).le(1_048_576))
        .select((
            comments::user_id,
            comments::parent_id,
            comments::body,
            text_or(author, "회원"),
            comments::is_deleted
                .is_not_distinct_from(true)
                .or(comments::user_id.is_null()),
            clock_timestamp()
                .at_time_zone("UTC")
                .le(comments::inserted_at + 30.minutes()),
            comments::updated_at,
        ))
        .for_update()
        .first(conn)
        .await
        .optional()?
        .ok_or(Error::Missing)
}
impl Database {
    pub async fn comment_site(&self, domain: &str) -> Result<Uuid, Error> {
        let domain = domain::domain(domain)?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        site(&mut conn, &domain, false).await
    }
    pub async fn comment_threads(&self, domain: &str, page: u32) -> Result<ThreadPage, Error> {
        let domain = domain::domain(domain)?;
        domain::page(page)?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .build_transaction()
            .repeatable_read()
            .read_only()
            .run(async move |conn| {
                let id = site(conn, &domain, false).await?;
                let mut roots = public_rows(conn, id, PublicSelection::Roots(page)).await?;
                let has_next = roots.len() > 20;
                roots.truncate(20);
                let ids: Vec<_> = roots
                    .iter()
                    .flat_map(|r| r.preview_ids.iter().copied())
                    .collect();
                // One bounded query for the first three replies of every root.
                let replies = public_rows(conn, id, PublicSelection::Preview(&ids)).await?;
                Ok(ThreadPage {
                    domain,
                    preview: false,
                    page,
                    has_next,
                    threads: roots
                        .into_iter()
                        .map(|r| Thread {
                            comment: r.dto(),
                            reply_count: r.reply_count,
                            replies: replies
                                .iter()
                                .filter(|c| c.parent_id == Some(r.id))
                                .map(PublicRow::dto)
                                .collect(),
                        })
                        .collect(),
                })
            })
            .await
    }
    pub async fn comment_replies(
        &self,
        domain: &str,
        parent: Uuid,
        page: u32,
    ) -> Result<ReplyPage, Error> {
        let domain = domain::domain(domain)?;
        domain::page(page)?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .build_transaction()
            .repeatable_read()
            .read_only()
            .run(async move |conn| {
                let id = site(conn, &domain, false).await?;
                let root = comment(conn, id, parent).await?;
                if root.parent_id.is_some() {
                    return Err(Error::Missing);
                }
                let mut replies =
                    public_rows(conn, id, PublicSelection::Replies(parent, page)).await?;
                let has_next = replies.len() > 20;
                replies.truncate(20);
                Ok(ReplyPage {
                    domain,
                    parent: parent.to_string(),
                    page,
                    has_next,
                    replies: replies.iter().map(PublicRow::dto).collect(),
                })
            })
            .await
    }
    pub async fn comment_access(
        &self,
        s: &AuthenticatedSession,
        domain: &str,
        ids: &[Uuid],
    ) -> Result<Access, Error> {
        let domain = domain::domain(domain)?;
        if ids.len() > 100 {
            return Err(Error::Invalid);
        }
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        #[derive(Queryable)]
        struct Rights {
            id: Uuid,
            own: bool,
            can_edit: bool,
            can_report: bool,
        }
        (&mut *conn)
            .transaction(async move |conn| {
                let member = authorize_action(conn, s, false).await?;
                let site = site(conn, &domain, true).await?;
                let author = comments::user_id.assume_not_null();
                let own = author.eq(s.member.id);
                let editable = clock_timestamp()
                    .at_time_zone("UTC")
                    .le(comments::inserted_at + 30.minutes());
                let reported = exists(
                    reports::table
                        .filter(reports::comment_id.eq(comments::id.nullable()))
                        .filter(reports::reporter_id.eq(s.member.id)),
                );
                let rows = comments::table
                    .filter(comments::server_id.eq(site))
                    .filter(comments::id.eq_any(ids))
                    .filter(comments::is_deleted.is_distinct_from(true))
                    .filter(comments::user_id.is_not_null())
                    .select((
                        comments::id,
                        own,
                        own.and(editable),
                        author.ne(s.member.id).and(diesel::dsl::not(reported)),
                    ))
                    .load::<Rights>(conn)
                    .await?;
                Ok(Access {
                    display_name: Some(member.display_name),
                    available: true,
                    permissions: rows
                        .into_iter()
                        .map(|r| Permission {
                            id: r.id.to_string(),
                            own: r.own,
                            can_edit: r.can_edit,
                            can_report: r.can_report,
                        })
                        .collect(),
                })
            })
            .await
    }
    pub async fn create_comment(
        &self,
        s: &AuthenticatedSession,
        domain: &str,
        parent: Option<Uuid>,
        body: String,
    ) -> Result<Comment, Error> {
        let domain = domain::domain(domain)?;
        let body = domain::text(body, 2000, true)?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        let (result, id) = (&mut *conn)
            .transaction(async move |conn| {
                authorize_action(conn, s, false).await?;
                let site = site(conn, &domain, true).await?;
                let recent = diesel::select(exists(
                    comments::table
                        .filter(comments::user_id.eq(s.member.id))
                        .filter(comments::server_id.eq(site))
                        .filter(
                            comments::inserted_at
                                .gt(clock_timestamp().at_time_zone("UTC") - 1.minute()),
                        ),
                ))
                .get_result::<bool>(conn)
                .await?;
                if recent {
                    return Err(Error::TooSoon);
                }
                if let Some(parent) = parent {
                    let p = locked(conn, site, parent).await?;
                    if p.parent_id.is_some() || p.deleted {
                        return Err(Error::Missing);
                    }
                }
                let id = Uuid::new_v4();
                let created = super::statement_timestamp().at_time_zone("UTC");
                diesel::insert_into(comments::table)
                    .values((
                        comments::id.eq(id),
                        comments::user_id.eq(s.member.id),
                        comments::server_id.eq(site),
                        comments::parent_id.eq(parent),
                        comments::body.eq(body),
                        comments::is_deleted.eq(false),
                        comments::inserted_at.eq(created),
                        comments::updated_at.eq(created),
                    ))
                    .execute(conn)
                    .await?;
                Ok::<_, Error>((comment(conn, site, id).await?, site))
            })
            .await?;
        domain::changes::notify(id);
        Ok(result)
    }
    pub async fn change_comment(
        &self,
        s: &AuthenticatedSession,
        domain: &str,
        id: Uuid,
        revision: NaiveDateTime,
        body: Option<String>,
    ) -> Result<Comment, Error> {
        let domain = domain::domain(domain)?;
        let body = body.map(|v| domain::text(v, 2000, true)).transpose()?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        let (result, site) = (&mut *conn)
            .transaction(async move |conn| {
                authorize_action(conn, s, false).await?;
                let site = site(conn, &domain, true).await?;
                let before = locked(conn, site, id).await?;
                if before.user_id != Some(s.member.id) || before.deleted {
                    return Err(Error::Missing);
                }
                if before.updated_at != revision {
                    return Err(Error::Conflict);
                }
                let updated = greatest_utc(
                    clock_timestamp().at_time_zone("UTC"),
                    comments::updated_at + 1.microsecond(),
                );
                if let Some(body) = body {
                    if !before.editable {
                        return Err(Error::TooLate);
                    }
                    if body != before.body {
                        diesel::update(comments::table.find(id))
                            .set((comments::body.eq(body), comments::updated_at.eq(updated)))
                            .execute(conn)
                            .await?;
                    }
                } else {
                    diesel::update(comments::table.find(id))
                        .set((
                            comments::is_deleted.eq(true),
                            comments::updated_at.eq(updated),
                        ))
                        .execute(conn)
                        .await?;
                }
                Ok::<_, Error>((comment(conn, site, id).await?, site))
            })
            .await?;
        domain::changes::notify(site);
        Ok(result)
    }
    pub async fn report_comment(
        &self,
        s: &AuthenticatedSession,
        domain: &str,
        id: Uuid,
        reason: Reason,
        detail: String,
    ) -> Result<(), Error> {
        let domain = domain::domain(domain)?;
        let detail = domain::text(detail, 500, false)?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                authorize_action(conn, s, false).await?;
                let site = site(conn, &domain, true).await?;
                let c = locked(conn, site, id).await?;
                if c.deleted || c.user_id == Some(s.member.id) {
                    return Err(Error::Missing);
                }
                let by_member = reports::table.filter(reports::reporter_id.eq(s.member.id));
                let duplicate =
                    diesel::select(exists(by_member.filter(reports::comment_id.eq(id))))
                        .get_result::<bool>(conn)
                        .await?;
                if duplicate {
                    return Err(Error::DuplicateReport);
                }
                let count = by_member
                    .filter(
                        reports::inserted_at.gt(clock_timestamp().at_time_zone("UTC") - 1.minute()),
                    )
                    .count()
                    .get_result::<i64>(conn)
                    .await?;
                if count >= 30 {
                    return Err(Error::ReportRate);
                }
                let report = Uuid::new_v4();
                let created = now.into_sql::<Timestamptz>().at_time_zone("UTC");
                diesel::insert_into(reports::table)
                    .values((
                        reports::id.eq(report),
                        reports::reporter_id.eq(s.member.id),
                        reports::comment_id.eq(id),
                        reports::reason.eq(reason.key()),
                        reports::detail.eq((!detail.is_empty()).then_some(detail)),
                        reports::status.eq("pending"),
                        reports::inserted_at.eq(created),
                        reports::updated_at.eq(created),
                    ))
                    .execute(conn)
                    .await?;
                diesel::insert_into(evidence::table)
                    .values((
                        evidence::report_id.eq(report),
                        evidence::body.eq(c.body),
                        evidence::author_name.eq(c.author_name),
                        evidence::comment_updated_at.eq(c.updated_at),
                    ))
                    .execute(conn)
                    .await?;
                Ok(())
            })
            .await
    }
}
#[cfg(test)]
mod tests;
