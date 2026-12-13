use super::{
    schema::{
        catalog_software as software, catalog_software_state as state, directory_sites as sites,
        legacy_sites as legacy, member_sessions as sessions, member_users as users,
        stored_files as files,
    },
    Database, StoreError,
};
use crate::backend::{
    auth,
    media::{Error, Target},
    storage::ObjectRef,
};
use crate::membership::ProfileMedia;
use diesel::{
    expression::IntoSql,
    prelude::*,
    sql_types::{Array, BigInt, Binary, Bool, Nullable, Text},
};
use diesel_async::RunQueryDsl;

// A live row (including an explicitly removed avatar) overrides the immutable
// legacy fallback. Never use COALESCE to resurrect a removed old picture.
const PROFILE: &str = "SELECT avatar_key,emojis FROM member_profile_media WHERE member_id=u.id UNION ALL SELECT avatar_key,emojis FROM legacy_members WHERE id=u.id AND NOT EXISTS(SELECT 1 FROM member_profile_media WHERE member_id=u.id)";

#[derive(Queryable)]
struct Row {
    hash: String,
    bytes: i64,
}

// An absent state row represents an unedited catalog entry (revision zero).
#[derive(Queryable)]
pub(crate) struct SoftwareMediaRow {
    name: String,
    pub(crate) revision: i64,
    pub(crate) logo_key: Option<String>,
    pub(crate) logo_hash: Option<String>,
    pub(crate) logo_bytes: Option<i64>,
    pub(crate) logo_metadata: Option<serde_json::Value>,
    pub(crate) header_key: Option<String>,
    pub(crate) header_hash: Option<String>,
    pub(crate) header_bytes: Option<i64>,
    pub(crate) header_metadata: Option<serde_json::Value>,
}

impl Database {
    pub(crate) async fn software_media_inventory(
        &self,
    ) -> Result<std::collections::HashMap<String, SoftwareMediaRow>, StoreError> {
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        let (logo, header) = diesel::alias!(files as logo, files as header);
        let revision = super::revision_or_zero(state::revision.nullable(), 0_i64);
        let rows = software::table
            .left_join(state::table.on(state::software_id.eq(software::id)))
            .left_join(
                logo.on(logo
                    .field(files::object_key)
                    .nullable()
                    .eq(software::logo_key)),
            )
            .left_join(
                header.on(header
                    .field(files::object_key)
                    .nullable()
                    .eq(state::header_key)),
            )
            .select((
                software::name,
                revision,
                software::logo_key,
                logo.field(files::sha256).nullable(),
                logo.field(files::byte_count).nullable(),
                state::logo_metadata.nullable(),
                state::header_key.nullable(),
                header.field(files::sha256).nullable(),
                header.field(files::byte_count).nullable(),
                state::header_metadata.nullable(),
            ))
            .load::<SoftwareMediaRow>(&mut conn)
            .await?;
        Ok(rows
            .into_iter()
            .map(|row| (row.name.clone(), row))
            .collect())
    }

    // Hold the same mapping fence as publishers and GC until the offline transfer finishes.
    pub(crate) async fn with_cutover_inventory<T, F, Fut>(
        &self,
        transfer: F,
    ) -> Result<T, StoreError>
    where
        T: Send,
        F: FnOnce(Vec<ObjectRef>) -> Fut + Send,
        Fut: std::future::Future<Output = Result<T, StoreError>> + Send,
    {
        use diesel_async::AsyncConnection;
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        (&mut *conn)
            .transaction(async move |conn| {
                diesel::sql_query("SET LOCAL idle_in_transaction_session_timeout = '10min'")
                    .execute(conn)
                    .await?;
                super::lock_stored_files(conn).await?;
                let rows = files::table
                    .select((files::sha256, files::byte_count))
                    .distinct()
                    .order((files::sha256, files::byte_count))
                    .load::<(String, i64)>(conn)
                    .await?;
                transfer(
                    rows.into_iter()
                        .map(|(hash, bytes)| ObjectRef { hash, bytes })
                        .collect(),
                )
                .await
            })
            .await
    }
}

impl Database {
    pub async fn media_reference(
        &self,
        target: &Target,
        token: Option<&str>,
    ) -> Result<Option<ObjectRef>, Error> {
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        let row = match target {
            Target::Software(name) => software::table
                .inner_join(files::table.on(files::object_key.nullable().eq(software::logo_key)))
                .filter(software::name.eq(name))
                .filter(
                    software::logo_key
                        .like("software-logos/%")
                        .or(software::logo_key.like("software/%")),
                )
                .select((files::sha256, files::byte_count))
                .first::<Row>(&mut conn)
                .await
                .optional(),
            Target::SoftwareHeader(name) => software::table
                .inner_join(state::table.on(state::software_id.eq(software::id)))
                .inner_join(files::table.on(files::object_key.nullable().eq(state::header_key)))
                .filter(software::name.eq(name))
                .filter(state::header_key.like("software-headers/%"))
                .select((files::sha256, files::byte_count))
                .first::<Row>(&mut conn)
                .await
                .optional(),
            Target::Site(domain) => sites::table
                .inner_join(legacy::table.on(legacy::id.eq(sites::id)))
                .inner_join(files::table.on(files::object_key.nullable().eq(legacy::favicon_key)))
                .filter(sites::domain.eq(domain))
                .filter(sites::is_hidden.eq(false))
                .filter(sites::is_force_hidden.eq(false))
                .filter(legacy::favicon_key.like("favicons/%"))
                .select((files::sha256, files::byte_count))
                .first::<Row>(&mut conn)
                .await
                .optional(),
            Target::OwnAvatar | Target::OwnEmoji(_) => {
                let hash = token
                    .and_then(auth::token_hash)
                    .ok_or(Error::Unauthorized)?;
                // Missing session -> unauthorized. An authenticated session without a matching
                // file returns one row with a NULL right side. Keep that distinction in one read.
                use super::schema::{legacy_members as old, member_profile_media as live};
                use diesel::dsl::{case_when, now};
                let name = match target {
                    Target::OwnEmoji(name) => Some(name.as_str()),
                    _ => None,
                };
                let live_key = case_when(
                    live::member_id.nullable().is_not_null(),
                    live::avatar_key.nullable(),
                )
                .otherwise(old::avatar_key.nullable());
                let emoji = case_when(
                    live::member_id.nullable().is_not_null(),
                    live::emojis.nullable(),
                )
                .otherwise(old::emojis.nullable());
                let key = case_when(
                    name.is_some().into_sql::<Bool>(),
                    emoji.retrieve_as_text(name.unwrap_or_default()).nullable(),
                )
                .otherwise(live_key);
                let prefix = if name.is_some() {
                    "emojis/%"
                } else {
                    "avatars/%"
                };
                let found = sessions::table
                    .inner_join(users::table.on(users::id.eq(sessions::member_id)))
                    .left_join(live::table.on(live::member_id.eq(users::id)))
                    .left_join(old::table.on(old::id.eq(users::id)))
                    .left_join(
                        files::table.on(files::object_key
                            .nullable()
                            .eq(key)
                            .and(files::object_key.like(prefix))),
                    )
                    .filter(sessions::token_hash.eq(&hash))
                    .filter(sessions::expires_at.gt(now))
                    .filter(users::is_banned.eq(false))
                    .select((files::sha256, files::byte_count).nullable())
                    .first::<Option<Row>>(&mut conn)
                    .await
                    .optional()
                    .map_err(|_| Error::Unavailable)?;
                Ok(found.ok_or(Error::Unauthorized)?)
            }
        }
        .map_err(|_| Error::Unavailable)?;
        row.map(|r| {
            let object = ObjectRef {
                hash: r.hash,
                bytes: r.bytes,
            };
            if object.valid() {
                Ok(object)
            } else {
                Err(Error::Unavailable)
            }
        })
        .transpose()
    }
    pub async fn own_profile_media(&self, token: &str) -> Result<ProfileMedia, auth::AuthError> {
        let hash = auth::token_hash(token).ok_or(auth::AuthError::Unauthenticated)?;
        #[derive(QueryableByName)]
        struct Profile {
            #[diesel(sql_type=Bool)]
            avatar_available: bool,
            #[diesel(sql_type=Array<Text>)]
            emojis: Vec<String>,
            #[diesel(sql_type=BigInt)]
            revision: i64,
            #[diesel(sql_type=Bool)]
            refreshing: bool,
            #[diesel(sql_type=Bool)]
            refresh_failed: bool,
            #[diesel(sql_type=Nullable<Text>)]
            source_account_id: Option<String>,
        }
        let mut conn = self
            .pool
            .get()
            .await
            .map_err(|_| auth::AuthError::Unavailable)?;
        let row=diesel::sql_query(format!("SELECT EXISTS(SELECT 1 FROM stored_files f WHERE f.object_key=l.avatar_key AND l.avatar_key LIKE 'avatars/%') AS avatar_available,ARRAY(SELECT e.key FROM jsonb_each_text(CASE WHEN jsonb_typeof(l.emojis)='object' THEN l.emojis ELSE '{{}}'::jsonb END) e JOIN stored_files f ON f.object_key=e.value AND e.value LIKE 'emojis/%' WHERE octet_length(e.key)<=1024 ORDER BY e.key LIMIT 32) AS emojis,coalesce(p.revision,0) AS revision,coalesce(p.request_id IS NOT NULL AND p.requested_at>now()-interval '2 minutes',false) AS refreshing,coalesce(p.refresh_failed OR (p.request_id IS NOT NULL AND p.requested_at<=now()-interval '2 minutes'),false) AS refresh_failed,p.source_account_id::text FROM member_sessions s JOIN member_users u ON u.id=s.member_id LEFT JOIN LATERAL ({PROFILE}) l ON true LEFT JOIN member_profile_media p ON p.member_id=u.id WHERE s.token_hash=$1 AND s.expires_at>now() AND NOT u.is_banned"))
   .bind::<Binary,_>(hash).get_result::<Profile>(&mut conn).await.optional().map_err(|_|auth::AuthError::Unavailable)?.ok_or(auth::AuthError::Unauthenticated)?;
        Ok(ProfileMedia {
            revision: row.revision,
            refreshing: row.refreshing,
            refresh_failed: row.refresh_failed,
            source_account_id: row.source_account_id,
            avatar_available: row.avatar_available,
            emojis: row
                .emojis
                .into_iter()
                .filter(|n| crate::backend::media::emoji_name(n))
                .collect(),
        })
    }
}

impl From<StoreError> for Error {
    fn from(_: StoreError) -> Self {
        Self::Unavailable
    }
}
#[cfg(test)]
mod tests;
