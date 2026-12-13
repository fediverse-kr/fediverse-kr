use super::*;
use crate::community::{OwnComment, OwnCommentPage};

#[derive(Queryable)]
struct OwnRow {
    id: Uuid,
    domain: Option<String>,
    server_available: bool,
    reply: bool,
    body: String,
    truncated: bool,
    inserted_at: NaiveDateTime,
}
impl Database {
    pub async fn own_comments(
        &self,
        session: &AuthenticatedSession,
        page: u32,
    ) -> Result<OwnCommentPage, Error> {
        domain::page(page)?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                authorize_action(conn, session, false).await?;
                // The session is the only owner selector. No actor/linked account
                // joins, no other authors' replies, and no public endpoint reuse.
                let visible = sites::is_hidden
                    .nullable()
                    .eq(false)
                    .and(sites::is_force_hidden.nullable().eq(false))
                    .is_not_distinct_from(true);
                let mut rows = comments::table
                    .left_join(sites::table.on(sites::id.eq(comments::server_id)))
                    .filter(comments::user_id.eq(session.member.id))
                    .filter(comments::is_deleted.is_distinct_from(true))
                    .order((comments::inserted_at.desc(), comments::id.desc()))
                    .limit(21)
                    .offset(i64::from(page) * 20)
                    .select((
                        comments::id,
                        sites::domain.nullable(),
                        visible,
                        comments::parent_id.is_not_null(),
                        left_text(comments::body, 2000),
                        char_length(comments::body).gt(2000),
                        comments::inserted_at,
                    ))
                    .load::<OwnRow>(conn)
                    .await?;
                let has_next = rows.len() > 20;
                rows.truncate(20);
                Ok(OwnCommentPage {
                    page,
                    has_next,
                    comments: rows
                        .into_iter()
                        .map(|row| OwnComment {
                            id: row.id.to_string(),
                            domain: row.domain,
                            server_available: row.server_available,
                            reply: row.reply,
                            body: row.body,
                            truncated: row.truncated,
                            created_at: row.inserted_at.and_utc().to_rfc3339(),
                        })
                        .collect(),
                })
            })
            .await
    }
}
