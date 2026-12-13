use super::{members::authorize_action, Database};
use crate::backend::db::schema::{
    legacy_members as legacy, media_deletions as deletions, member_linked_accounts as accounts,
    member_profile_media as media, member_users as users, stored_files as files,
};
use crate::backend::{
    auth::{AuthError, AuthenticatedSession},
    profile_refresh::{Asset, Authority, BatchJob, Download, Downloads, Error, Ticket},
    storage::{self, ObjectStore},
};
use chrono::{DateTime, Utc};
#[cfg(test)]
use diesel::sql_types::{BigInt, Text, Uuid as SqlUuid};
use diesel::{
    dsl::{exists, now},
    prelude::*,
    sql_types::Timestamptz,
};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use serde_json::{Map, Value};
use uuid::Uuid;
mod batches;

impl From<diesel::result::Error> for Error {
    fn from(_: diesel::result::Error) -> Self {
        Self::Unavailable
    }
}

#[derive(Queryable)]
struct Account {
    actor_url: String,
    handle: String,
}

#[derive(Queryable)]
struct Row {
    source: Option<Uuid>,
    avatar: Option<String>,
    emojis: Value,
    request: Option<Uuid>,
    cooling: bool,
}

async fn media_record(conn: &mut AsyncPgConnection, member: Uuid) -> Result<Option<Row>, Error> {
    use diesel::pg::expression::extensions::IntervalDsl;
    let cutoff = now.into_sql::<Timestamptz>() - 1.minute();
    let cooling = media::requested_at
        .is_not_null()
        .and(media::requested_at.assume_not_null().gt(cutoff));
    Ok(media::table
        .find(member)
        .select((
            media::source_account_id,
            media::avatar_key,
            media::emojis,
            media::request_id,
            cooling,
        ))
        .first(conn)
        .await
        .optional()?)
}

async fn row(conn: &mut AsyncPgConnection, member: Uuid) -> Result<Row, Error> {
    media_record(conn, member).await?.ok_or(Error::Unavailable)
}

async fn ensure_media(
    conn: &mut AsyncPgConnection,
    member: Uuid,
    source: Option<Uuid>,
) -> Result<(), Error> {
    use diesel::{
        dsl::{case_when, jsonb_typeof},
        sql_types::{Nullable, Uuid as SqlUuid},
    };
    let emojis = legacy::emojis.nullable();
    let seed = users::table
        .left_join(legacy::table.on(legacy::id.eq(users::id)))
        .filter(users::id.eq(member))
        .select((
            users::id,
            source.into_sql::<Nullable<SqlUuid>>(),
            legacy::avatar_key.nullable(),
            case_when(jsonb_typeof(emojis).eq("object"), emojis.assume_not_null())
                .otherwise(Value::Object(Map::new())),
        ));
    diesel::insert_into(media::table)
        .values(seed)
        .into_columns((
            media::member_id,
            media::source_account_id,
            media::avatar_key,
            media::emojis,
        ))
        .on_conflict_do_nothing()
        .execute(conn)
        .await?;
    Ok(())
}

async fn account(
    conn: &mut AsyncPgConnection,
    session: &AuthenticatedSession,
    id: Uuid,
) -> Result<Account, Error> {
    authorize_action(conn, session, false).await?;
    accounts::table
        .filter(accounts::id.eq(id))
        .filter(accounts::member_id.eq(session.member.id))
        .select((accounts::actor_url, accounts::handle))
        .first::<Account>(conn)
        .await
        .optional()?
        .ok_or(Error::Auth(AuthError::AccountNotFound))
}

async fn current(conn: &mut AsyncPgConnection, ticket: &Ticket) -> Result<Row, Error> {
    match &ticket.authority {
        Authority::Member(session) => {
            if session.member.id != ticket.member {
                return Err(Error::Superseded);
            }
            let account = account(conn, session, ticket.account.ok_or(Error::Superseded)?).await?;
            if Some(account.actor_url) != ticket.actor_id {
                return Err(Error::ActorChanged);
            }
        }
        Authority::Batch(job) => {
            batches::authorize_job(conn, job).await?;
            let source = batches::source(conn, job.member)
                .await?
                .ok_or(Error::Superseded)?;
            if job.member != ticket.member
                || source.account != ticket.account
                || source.actor_id != ticket.actor_id
                || source.handle != ticket.handle
            {
                return Err(Error::Superseded);
            }
        }
    }
    let row = row(conn, ticket.member).await?;
    if row.request != Some(ticket.request) {
        return Err(Error::Superseded);
    }
    Ok(row)
}

fn keys(avatar: Option<&String>, emojis: &Value) -> Result<Vec<String>, Error> {
    let emojis = emojis.as_object().ok_or(Error::Unavailable)?;
    Ok(avatar
        .into_iter()
        .cloned()
        .chain(emojis.values().filter_map(Value::as_str).map(str::to_owned))
        .collect())
}

impl Database {
    pub(crate) async fn begin_profile_refresh(
        &self,
        session: &AuthenticatedSession,
        id: Uuid,
        automatic: bool,
    ) -> Result<Option<Ticket>, Error> {
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async |conn| {
                let account = account(conn, session, id).await?;
                ensure_media(conn, session.member.id, None).await?;
                let before = row(conn, session.member.id).await?;
                // Linking/re-authenticating another identity must not silently change
                // the profile source that the member already chose.
                if automatic && before.source.is_some_and(|source| source != id) {
                    return Ok(None);
                }
                if before.cooling {
                    return Err(Error::Busy);
                }
                let request = Uuid::new_v4();
                diesel::update(media::table.filter(media::member_id.eq(session.member.id)))
                    .set((
                        media::request_id.eq(Some(request)),
                        media::requested_at.eq(now.into_sql::<Timestamptz>().nullable()),
                        media::refresh_failed.eq(false),
                    ))
                    .execute(conn)
                    .await?;
                Ok(Some(Ticket {
                    authority: Authority::Member(session.clone()),
                    member: session.member.id,
                    account: Some(id),
                    actor_id: Some(account.actor_url),
                    handle: account.handle,
                    request,
                }))
            })
            .await
    }

    pub(crate) async fn fail_profile_refresh(&self, ticket: &Ticket) -> Result<(), Error> {
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        // This only closes this exact request; it cannot alter files/ownership.
        diesel::update(
            media::table
                .filter(media::member_id.eq(ticket.member))
                .filter(media::request_id.eq(Some(ticket.request))),
        )
        .set((
            media::request_id.eq(None::<Uuid>),
            media::refresh_failed.eq(true),
        ))
        .execute(&mut conn)
        .await?;
        Ok(())
    }

    pub(crate) async fn finish_profile_refresh(
        &self,
        ticket: &Ticket,
        store: &ObjectStore,
        files: Downloads,
    ) -> Result<u32, Error> {
        let mutation = store.try_mutation().map_err(|e| match e {
            storage::Error::Busy => Error::Busy,
            _ => Error::Unavailable,
        })?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        // Reserve orphan cleanup BEFORE any immutable publication. Both this
        // phase and the final commit recheck session, link and request identity.
        (&mut *conn)
            .transaction::<_, Error, _>(async |conn| {
                current(conn, ticket).await?;
                crate::backend::db::lock_stored_files(conn).await?;
                for file in std::iter::once(&files.avatar).chain(files.emojis.values()) {
                    if let Download::Image(file) = file {
                        let invalid = diesel::select(
                            exists(
                                files::table
                                    .filter(files::sha256.eq(&file.object.hash))
                                    .filter(files::byte_count.ne(file.object.bytes)),
                            )
                            .or(exists(
                                deletions::table
                                    .filter(deletions::sha256.eq(&file.object.hash))
                                    .filter(deletions::byte_count.ne(file.object.bytes)),
                            )),
                        )
                        .get_result::<bool>(conn)
                        .await?;
                        if invalid {
                            return Err(Error::Unavailable);
                        }
                        diesel::insert_into(deletions::table)
                            .values((
                                deletions::sha256.eq(&file.object.hash),
                                deletions::byte_count.eq(file.object.bytes),
                            ))
                            .on_conflict_do_nothing()
                            .execute(conn)
                            .await?;
                    }
                }
                Ok(())
            })
            .await?;
        let result = (&mut *conn)
            .transaction(async |conn| {
                let before = current(conn, ticket).await?;
                let old_keys = keys(before.avatar.as_ref(), &before.emojis)?;
                let old_emojis = &before.emojis;
                crate::backend::db::lock_stored_files(conn).await?;
                let avatar = match files.avatar {
                    Download::Absent => None,
                    Download::Failed => before.avatar,
                    Download::Image(asset) => {
                        Some(publish(conn, &mutation, "avatars", asset).await?)
                    }
                };
                let mut emojis = Map::new();
                for (name, download) in files.emojis {
                    let key = match download {
                        Download::Image(asset) => {
                            Some(publish(conn, &mutation, "emojis", asset).await?)
                        }
                        Download::Failed => old_emojis
                            .get(&name)
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        Download::Absent => None,
                    };
                    if let Some(key) = key {
                        emojis.insert(name, Value::String(key));
                    }
                }
                diesel::update(media::table.filter(media::member_id.eq(ticket.member)))
                    .set((
                        media::source_account_id.eq(ticket.account),
                        media::avatar_key.eq(avatar),
                        media::emojis.eq(Value::Object(emojis)),
                        media::revision.eq(media::revision + 1),
                        media::request_id.eq(None::<Uuid>),
                        media::refreshed_at.eq(now.into_sql::<Timestamptz>().nullable()),
                        media::refresh_failed.eq(files.failed > 0),
                    ))
                    .execute(conn)
                    .await?;
                super::media_cleanup::retire_keys(conn, &old_keys)
                    .await
                    .map_err(|_| Error::Unavailable)?;
                Ok(files.failed)
            })
            .await;
        drop(mutation);
        result
    }
}

async fn publish(
    conn: &mut AsyncPgConnection,
    mutation: &storage::Mutation,
    prefix: &str,
    asset: Asset,
) -> Result<String, Error> {
    mutation
        .publish(asset.object.clone(), asset.bytes)
        .await
        .map_err(|_| Error::Unavailable)?;
    let key = format!("{prefix}/{}", Uuid::new_v4().simple());
    diesel::insert_into(files::table)
        .values((
            files::object_key.eq(&key),
            files::sha256.eq(asset.object.hash),
            files::byte_count.eq(asset.object.bytes),
        ))
        .execute(conn)
        .await?;
    Ok(key)
}

pub(super) async fn detach(
    conn: &mut AsyncPgConnection,
    member: Uuid,
    account: Uuid,
) -> Result<(), AuthError> {
    let before = media_record(conn, member)
        .await
        .map_err(|_| AuthError::Unavailable)?
        .filter(|row| row.source == Some(account));
    // Invalidate any in-flight request, including one switching source.
    diesel::update(media::table.filter(media::member_id.eq(member)))
        .set(media::request_id.eq(None::<Uuid>))
        .execute(conn)
        .await?;
    if let Some(before) = before {
        let keys =
            keys(before.avatar.as_ref(), &before.emojis).map_err(|_| AuthError::Unavailable)?;
        diesel::update(media::table.filter(media::member_id.eq(member)))
            .set((
                media::source_account_id.eq(None::<Uuid>),
                media::avatar_key.eq(None::<String>),
                media::emojis.eq(Value::Object(Map::new())),
                media::revision.eq(media::revision + 1),
                media::refreshed_at.eq(None::<DateTime<Utc>>),
                media::refresh_failed.eq(false),
            ))
            .execute(conn)
            .await?;
        super::media_cleanup::retire_keys(conn, &keys)
            .await
            .map_err(|_| AuthError::Unavailable)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
