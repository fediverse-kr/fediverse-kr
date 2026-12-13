//! Runtime file retirement. The import inventory is deliberately not edited.
//! No storage IO happens in the membership transaction: only durable intent.
use super::{
    schema::{media_deletions as queue, stored_files as files},
    Database, StoreError,
};
use crate::backend::storage::{self, ObjectRef, ObjectStore};
use diesel::{
    dsl::{exists, now},
    pg::expression::extensions::IntervalDsl,
    prelude::*,
    sql_types::{Array, Text, Timestamptz, Uuid as SqlUuid},
};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

#[cfg(test)]
mod tests;

#[derive(QueryableByName)]
struct Key {
    #[diesel(sql_type = Text)]
    key: String,
}
#[cfg(test)]
use diesel::sql_types::{BigInt, Bool};
#[cfg(test)]
#[derive(QueryableByName)]
struct Flag {
    #[diesel(sql_type = Bool)]
    value: bool,
}

pub(super) async fn member_keys(
    conn: &mut AsyncPgConnection,
    member: Uuid,
) -> Result<Vec<String>, StoreError> {
    Ok(diesel::sql_query("SELECT avatar_key AS key FROM legacy_members WHERE id=$1 AND avatar_key LIKE 'avatars/%'
        UNION SELECT e.value #>> '{}' AS key FROM legacy_members m
        CROSS JOIN LATERAL jsonb_each(CASE WHEN jsonb_typeof(m.emojis)='object' THEN m.emojis ELSE '{}'::jsonb END) e
        WHERE m.id=$1 AND jsonb_typeof(e.value)='string' AND (e.value #>> '{}') LIKE 'emojis/%'
        UNION SELECT avatar_key FROM member_profile_media WHERE member_id=$1 AND avatar_key IS NOT NULL
        UNION SELECT e.value FROM member_profile_media m CROSS JOIN LATERAL jsonb_each_text(m.emojis) e WHERE m.member_id=$1")
        .bind::<SqlUuid,_>(member).load::<Key>(conn).await?.into_iter().map(|r|r.key).collect())
}

/// Called after the member's legacy row is removed, within that same transaction.
/// Serialize mapping retirement, so two members retiring one shared key cannot
/// both observe the other's uncommitted reference and leave it behind forever.
pub(super) async fn retire_keys(
    conn: &mut AsyncPgConnection,
    keys: &[String],
) -> Result<(), StoreError> {
    if keys.is_empty() {
        return Ok(());
    }
    crate::backend::db::lock_stored_files(conn).await?;
    diesel::sql_query("WITH retired AS (
        DELETE FROM stored_files f WHERE f.object_key=ANY($1)
        AND NOT EXISTS(SELECT 1 FROM legacy_members m WHERE m.avatar_key=f.object_key)
        AND NOT EXISTS(SELECT 1 FROM legacy_members m CROSS JOIN LATERAL jsonb_each(
            CASE WHEN jsonb_typeof(m.emojis)='object' THEN m.emojis ELSE '{}'::jsonb END) e
            WHERE jsonb_typeof(e.value)='string' AND e.value #>> '{}' = f.object_key)
        AND NOT EXISTS(SELECT 1 FROM legacy_sites s WHERE s.favicon_key=f.object_key)
        AND NOT EXISTS(SELECT 1 FROM member_profile_media m WHERE m.avatar_key=f.object_key)
        AND NOT EXISTS(SELECT 1 FROM member_profile_media m CROSS JOIN LATERAL jsonb_each_text(m.emojis) e WHERE e.value=f.object_key)
        AND NOT EXISTS(SELECT 1 FROM catalog_software s WHERE s.logo_key=f.object_key)
        AND NOT EXISTS(SELECT 1 FROM catalog_software_state t WHERE t.header_key=f.object_key)
        RETURNING sha256,byte_count)
        INSERT INTO media_deletions(sha256,byte_count) SELECT DISTINCT sha256,byte_count FROM retired
        ON CONFLICT(sha256) DO NOTHING")
        .bind::<Array<Text>,_>(keys).execute(conn).await?;
    Ok(())
}

impl Database {
    pub(crate) async fn collect_retired_media(
        &self,
        store: &ObjectStore,
    ) -> Result<bool, StoreError> {
        // FS before PG. The handle also remains in the blocking OpenDAL job if
        // this future or the database connection disappears during deletion.
        let mutation = match store.try_mutation() {
            Ok(mutation) => mutation,
            Err(storage::Error::Busy) => return Ok(false),
            Err(_) => return Err(StoreError),
        };
        self.collect_retired_media_with(|object| mutation.delete_unreferenced(object))
            .await
    }

    /// One item, one bounded-size Fs operation. Transaction lock is the ownership
    /// DB fence; abort/crash rolls back acknowledgement, so a missing file is retried
    /// idempotently. No timeout may detach IO and then acknowledge its job.
    /// Real IO additionally owns the storage mutation guard above. Writers need
    /// both fences, in FS -> PG order, through mapping commit.
    async fn collect_retired_media_with<F, Fut>(&self, delete: F) -> Result<bool, StoreError>
    where
        F: FnOnce(ObjectRef) -> Fut + Send,
        Fut: std::future::Future<Output = Result<(), storage::Error>> + Send,
    {
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        if !diesel::select(exists(queue::table.filter(queue::available_at.le(now))))
            .get_result::<bool>(&mut conn)
            .await?
        {
            return Ok(false);
        }
        (&mut *conn)
            .transaction(async move |conn| {
                // NOWAIT keeps cleanup from holding up a busy metadata writer. The
                // supervisor backs off instead of spinning or widening the lock set.
                diesel::sql_query("LOCK TABLE stored_files IN SHARE ROW EXCLUSIVE MODE NOWAIT")
                    .execute(conn)
                    .await?;
                let Some((hash, bytes, attempts)) = queue::table
                    .filter(queue::available_at.le(now))
                    .order((queue::available_at, queue::sha256))
                    .select((queue::sha256, queue::byte_count, queue::attempts))
                    .for_update()
                    .skip_locked()
                    .first::<(String, i64, i32)>(conn)
                    .await
                    .optional()?
                else {
                    return Ok(false);
                };
                let referenced =
                    diesel::select(exists(files::table.filter(files::sha256.eq(&hash))))
                        .get_result::<bool>(conn)
                        .await?;
                let result = if referenced {
                    Ok(())
                } else {
                    delete(ObjectRef {
                        hash: hash.clone(),
                        bytes,
                    })
                    .await
                };
                if result.is_ok() {
                    diesel::delete(queue::table.find(hash))
                        .execute(conn)
                        .await?;
                } else {
                    // attempts is read under this transaction's row lock. Double the delay up to one hour.
                    let minutes = (1_i32 << attempts.clamp(0, 6)).min(60);
                    diesel::update(queue::table.find(hash))
                        .set((
                            queue::available_at
                                .eq(now.into_sql::<Timestamptz>() + minutes.minutes()),
                            queue::attempts.eq(attempts.saturating_add(1).min(65535)),
                        ))
                        .execute(conn)
                        .await?;
                    // No error text, original paths, member identities or hashes.
                    eprintln!("Media cleanup deferred; retry scheduled");
                }
                Ok(true)
            })
            .await
    }
}
