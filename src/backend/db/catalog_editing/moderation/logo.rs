//! Storage guard -> admin gate -> member/session -> catalog -> mapping locks.
//! Durable orphan intent precedes IO. Catalog/mapping/audit/old-key retirement
//! then commit together; neither HTTP cancellation nor PG loss abandons IO locks.
use super::*;
use crate::backend::{
    catalog_logos::Logo,
    db::schema::{
        catalog_software as software_table, catalog_software_edits as edits_table,
        catalog_software_state as state_table, media_deletions, stored_files,
    },
    storage::{self, ObjectStore},
};
use crate::directory::SoftwareMediaMetadata;
use serde_json::{json, Value};

fn metadata_value(value: Option<&SoftwareMediaMetadata>) -> Result<Option<Value>, Error> {
    value
        .map(|value| serde_json::to_value(value).map_err(|_| Error::Invalid))
        .transpose()
}

struct CurrentMedia {
    key: Option<String>,
    metadata: Option<Value>,
}

async fn current_media(
    conn: &mut AsyncPgConnection,
    id: i64,
    role: dto::MediaRole,
) -> Result<CurrentMedia, Error> {
    match role {
        dto::MediaRole::Logo => {
            let key = software_table::table
                .filter(software_table::id.eq(id))
                .select(software_table::logo_key)
                .first::<Option<String>>(conn)
                .await
                .optional()?
                .ok_or(Error::Missing)?;
            let metadata = state_table::table
                .filter(state_table::software_id.eq(id))
                .select(state_table::logo_metadata)
                .first::<Option<Value>>(conn)
                .await
                .optional()?
                .flatten();
            Ok(CurrentMedia { key, metadata })
        }
        dto::MediaRole::Header => Ok(state_table::table
            .filter(state_table::software_id.eq(id))
            .select((state_table::header_key, state_table::header_metadata))
            .first::<(Option<String>, Option<Value>)>(conn)
            .await
            .optional()?
            .map(|(key, metadata)| CurrentMedia { key, metadata })
            .ok_or(Error::Missing)?),
    }
}

async fn operator_audit(
    conn: &mut AsyncPgConnection,
    software_id: i64,
    revision: i64,
    action: &str,
    note: &str,
    before: &Value,
    after: &Value,
) -> Result<(), Error> {
    diesel::insert_into(super::admin_events_table::table)
        .values((
            super::admin_events_table::software_id.eq(Some(software_id)),
            super::admin_events_table::revision.eq(revision),
            super::admin_events_table::action.eq(action),
            super::admin_events_table::note.eq(note),
            super::admin_events_table::before_value.eq(before.clone()),
            super::admin_events_table::after_value.eq(after.clone()),
        ))
        .execute(conn)
        .await?;
    Ok(())
}

async fn checks(
    conn: &mut AsyncPgConnection,
    s: Option<&AuthenticatedSession>,
    operator: bool,
) -> Result<(), Error> {
    if operator {
        Ok(())
    } else {
        let s = s.ok_or(Error::Forbidden)?;
        admin(conn, s, true).await?;
        writable(conn, s).await
    }
}

async fn inconsistent(conn: &mut AsyncPgConnection, hash: &str, bytes: i64) -> Result<bool, Error> {
    let stored_mismatch = diesel::select(diesel::dsl::exists(
        stored_files::table
            .filter(stored_files::sha256.eq(hash))
            .filter(stored_files::byte_count.ne(bytes)),
    ))
    .get_result::<bool>(conn)
    .await?;
    if stored_mismatch {
        return Ok(true);
    }
    diesel::select(diesel::dsl::exists(
        media_deletions::table
            .filter(media_deletions::sha256.eq(hash))
            .filter(media_deletions::byte_count.ne(bytes)),
    ))
    .get_result::<bool>(conn)
    .await
    .map_err(Error::from)
}

async fn apply_media(
    db: &Database,
    s: Option<&AuthenticatedSession>,
    operator: bool,
    store: &ObjectStore,
    request: dto::MediaRequest,
    media: Option<Logo>,
) -> Result<dto::Software, Error> {
    let mutation = store.try_mutation().map_err(|e| match e {
        storage::Error::Busy => Error::RateLimited,
        _ => Error::Unavailable,
    })?;
    let mut conn = db.pool.get().await.map_err(|_| Error::Unavailable)?;

    if let Some(media) = media.as_ref() {
        (&mut *conn)
            .transaction::<_, Error, _>(async |conn| {
                checks(conn, s, operator).await?;
                let before = row(conn, &request.name, true).await?;
                if before.revision != request.revision {
                    return Err(Error::Conflict);
                }
                crate::backend::db::lock_stored_files(conn).await?;
                let inconsistent =
                    inconsistent(conn, &media.object.hash, media.object.bytes).await?;
                if inconsistent {
                    return Err(Error::Unavailable);
                }
                let already_stored = stored_files::table
                    .filter(stored_files::sha256.eq(&media.object.hash))
                    .filter(stored_files::byte_count.eq(media.object.bytes))
                    .select(stored_files::object_key)
                    .first::<String>(conn)
                    .await
                    .optional()?
                    .is_some();
                if already_stored {
                    return Ok(());
                }
                diesel::insert_into(media_deletions::table)
                    .values((
                        media_deletions::sha256.eq(&media.object.hash),
                        media_deletions::byte_count.eq(media.object.bytes),
                    ))
                    .on_conflict_do_nothing()
                    .execute(conn)
                    .await?;
                Ok(())
            })
            .await?;
    }

    let result = (&mut *conn)
        .transaction(async |conn| {
            checks(conn, s, operator).await?;
            let before = row(conn, &request.name, true).await?;
            if before.revision != request.revision {
                return Err(Error::Conflict);
            }
            crate::backend::db::lock_stored_files(conn).await?;
            diesel::insert_into(state_table::table)
                .values(state_table::software_id.eq(before.id))
                .on_conflict_do_nothing()
                .execute(conn)
                .await?;
            let current = current_media(conn, before.id, request.role).await?;
            let metadata_only = media.is_none() && request.metadata.is_some();
            if metadata_only && current.key.is_none() {
                return Err(Error::Invalid);
            }
            let next_metadata = if media.is_some() || metadata_only {
                metadata_value(request.metadata.as_ref())?.or_else(|| current.metadata.clone())
            } else {
                None
            };
            let current_object = if let Some(key) = current.key.as_deref() {
                stored_files::table
                    .filter(stored_files::object_key.eq(key))
                    .select((stored_files::sha256, stored_files::byte_count))
                    .first::<(String, i64)>(conn)
                    .await
                    .optional()?
            } else {
                None
            };
            let same_object = media.as_ref().is_some_and(|media| {
                current_object
                    .as_ref()
                    .is_some_and(|old| old.0 == media.object.hash && old.1 == media.object.bytes)
            });
            if !metadata_only
                && media.is_none()
                && current.key.is_none()
                && current.metadata.is_none()
                || (same_object || metadata_only) && current.metadata == next_metadata
            {
                return software(conn, &request.name).await;
            }

            let old_key = current.key.clone();
            let (key, after_value) = if metadata_only {
                (
                    current.key.clone(),
                    json!({"present":true,"metadata":request.metadata}),
                )
            } else if let Some(media) = media {
                let key = if same_object {
                    current.key.clone().ok_or(Error::Unavailable)?
                } else {
                    mutation
                        .publish(media.object.clone(), media.bytes)
                        .await
                        .map_err(|_| Error::Unavailable)?;
                    let prefix = match request.role {
                        dto::MediaRole::Logo => "software-logos",
                        dto::MediaRole::Header => "software-headers",
                    };
                    let key = format!("{prefix}/{}", uuid::Uuid::new_v4().simple());
                    diesel::insert_into(stored_files::table)
                        .values((
                            stored_files::object_key.eq(&key),
                            stored_files::sha256.eq(&media.object.hash),
                            stored_files::byte_count.eq(media.object.bytes),
                        ))
                        .execute(conn)
                        .await?;
                    key
                };
                // Publication and its durable mapping succeeded in this same
                // transaction. Retire only the provisional orphan intent.
                diesel::delete(
                    media_deletions::table.filter(media_deletions::sha256.eq(&media.object.hash)),
                )
                .execute(conn)
                .await?;
                (
                    Some(key),
                    json!({"present":true,"mime":media.mime,"bytes":media.object.bytes}),
                )
            } else {
                (None, Value::Null)
            };
            if before.revision == 0 {
                diesel::insert_into(edits_table::table)
                    .values((
                        edits_table::software_id.eq(before.id),
                        edits_table::revision.eq(0_i64),
                        edits_table::action.eq("baseline"),
                        edits_table::summary.eq("기존 카탈로그"),
                        edits_table::snapshot.eq(before.snapshot.clone()),
                    ))
                    .execute(conn)
                    .await?;
            }
            match request.role {
                dto::MediaRole::Logo => {
                    diesel::update(software_table::table.filter(software_table::id.eq(before.id)))
                        .set((
                            software_table::logo_key.eq(&key),
                            software_table::updated_at.eq(now.into_sql::<Timestamp>()),
                        ))
                        .execute(conn)
                        .await?;
                    diesel::update(
                        state_table::table.filter(state_table::software_id.eq(before.id)),
                    )
                    .set(state_table::logo_metadata.eq(next_metadata.clone()))
                    .execute(conn)
                    .await?;
                }
                dto::MediaRole::Header => {
                    diesel::update(
                        state_table::table.filter(state_table::software_id.eq(before.id)),
                    )
                    .set((
                        state_table::header_key.eq(&key),
                        state_table::header_metadata.eq(next_metadata.clone()),
                    ))
                    .execute(conn)
                    .await?;
                    diesel::update(software_table::table.filter(software_table::id.eq(before.id)))
                        .set(software_table::updated_at.eq(now.into_sql::<Timestamp>()))
                        .execute(conn)
                        .await?;
                }
            }
            diesel::update(state_table::table.filter(state_table::software_id.eq(before.id)))
                .set(state_table::revision.eq(state_table::revision + 1_i64))
                .execute(conn)
                .await?;
            let after = row(conn, &request.name, false).await?;
            if !operator {
                append(
                    conn,
                    &after,
                    s.ok_or(Error::Forbidden)?,
                    "admin_settings",
                    match (request.role, key.is_some()) {
                        (dto::MediaRole::Logo, true) => "로고 변경",
                        (dto::MediaRole::Logo, false) => "로고 제거",
                        (dto::MediaRole::Header, true) => "헤더 변경",
                        (dto::MediaRole::Header, false) => "헤더 제거",
                    },
                )
                .await?;
                audit(
                    conn,
                    s.ok_or(Error::Forbidden)?,
                    (Some(before.id), None),
                    after.revision,
                    match request.role {
                        dto::MediaRole::Logo => "logo",
                        dto::MediaRole::Header => "header",
                    },
                    &request.note,
                    &json!({"present":old_key.is_some()}),
                    &after_value,
                )
                .await?;
            } else {
                operator_audit(
                    conn,
                    before.id,
                    after.revision,
                    match request.role {
                        dto::MediaRole::Logo => "logo",
                        dto::MediaRole::Header => "header",
                    },
                    &request.note,
                    &json!({"present":old_key.is_some()}),
                    &after_value,
                )
                .await?;
            }
            if let Some(old) = old_key {
                crate::backend::db::media_cleanup::retire_keys(conn, &[old])
                    .await
                    .map_err(|_| Error::Unavailable)?;
            }
            software(conn, &request.name).await
        })
        .await;
    drop(mutation);
    result
}

impl Database {
    pub(crate) async fn moderate_software_logo(
        &self,
        s: &AuthenticatedSession,
        store: &ObjectStore,
        request: dto::LogoRequest,
        logo: Option<Logo>,
    ) -> Result<dto::Software, Error> {
        let request = policy::logo(request)?;
        apply_media(
            self,
            Some(s),
            false,
            store,
            dto::MediaRequest {
                name: request.name,
                revision: request.revision,
                role: dto::MediaRole::Logo,
                note: request.note,
                data: request.data,
                metadata: request.metadata,
            },
            logo,
        )
        .await
    }

    pub(crate) async fn moderate_software_media(
        &self,
        s: &AuthenticatedSession,
        store: &ObjectStore,
        request: dto::MediaRequest,
        media: Option<Logo>,
    ) -> Result<dto::Software, Error> {
        apply_media(self, Some(s), false, store, request, media).await
    }

    pub(crate) async fn moderate_software_media_batch_operator(
        &self,
        store: &ObjectStore,
        name: String,
        revision: i64,
        logo: Option<(dto::MediaRequest, Logo)>,
        header: Option<(dto::MediaRequest, Logo)>,
    ) -> Result<dto::Software, Error> {
        apply_operator_batch(self, store, name, revision, logo, header).await
    }
}

async fn apply_operator_batch(
    db: &Database,
    store: &ObjectStore,
    name: String,
    revision: i64,
    logo: Option<(dto::MediaRequest, Logo)>,
    header: Option<(dto::MediaRequest, Logo)>,
) -> Result<dto::Software, Error> {
    let mutation = store.try_mutation().map_err(|e| match e {
        storage::Error::Busy => Error::RateLimited,
        _ => Error::Unavailable,
    })?;
    let mut conn = db.pool.get().await.map_err(|_| Error::Unavailable)?;
    let candidates = [
        logo.as_ref().map(|(_, v)| v),
        header.as_ref().map(|(_, v)| v),
    ];
    (&mut *conn)
        .transaction::<_, Error, _>(async |conn| {
            let before = row(conn, &name, true).await?;
            if before.revision != revision {
                return Err(Error::Conflict);
            }
            crate::backend::db::lock_stored_files(conn).await?;
            for media in candidates.into_iter().flatten() {
                let inconsistent =
                    inconsistent(conn, &media.object.hash, media.object.bytes).await?;
                if inconsistent {
                    return Err(Error::Unavailable);
                }
                let already_stored = stored_files::table
                    .filter(stored_files::sha256.eq(&media.object.hash))
                    .filter(stored_files::byte_count.eq(media.object.bytes))
                    .select(stored_files::object_key)
                    .first::<String>(conn)
                    .await
                    .optional()?
                    .is_some();
                if !already_stored {
                    diesel::insert_into(media_deletions::table)
                        .values((
                            media_deletions::sha256.eq(&media.object.hash),
                            media_deletions::byte_count.eq(media.object.bytes),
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
            let before = row(conn, &name, true).await?;
            if before.revision != revision {
                return Err(Error::Conflict);
            }
            crate::backend::db::lock_stored_files(conn).await?;
            diesel::insert_into(state_table::table)
                .values(state_table::software_id.eq(before.id))
                .on_conflict_do_nothing()
                .execute(conn)
                .await?;
            let mut changed = false;
            let mut old_keys = Vec::new();
            let mut audit_after = serde_json::Map::new();
            for (role, operation) in [
                (dto::MediaRole::Logo, logo),
                (dto::MediaRole::Header, header),
            ] {
                let Some((request, media)) = operation else {
                    continue;
                };
                let current = current_media(conn, before.id, role).await?;
                let current_object = if let Some(key) = current.key.as_deref() {
                    stored_files::table
                        .filter(stored_files::object_key.eq(key))
                        .select((stored_files::sha256, stored_files::byte_count))
                        .first::<(String, i64)>(conn)
                        .await
                        .optional()?
                } else {
                    None
                };
                let metadata = metadata_value(request.metadata.as_ref())?;
                if current_object
                    .as_ref()
                    .is_some_and(|old| old.0 == media.object.hash && old.1 == media.object.bytes)
                    && current.metadata == metadata
                {
                    continue;
                }
                changed = true;
                if let Some(old) = current.key {
                    old_keys.push(old);
                }
                mutation
                    .publish(media.object.clone(), media.bytes)
                    .await
                    .map_err(|_| Error::Unavailable)?;
                let prefix = match role {
                    dto::MediaRole::Logo => "software-logos",
                    dto::MediaRole::Header => "software-headers",
                };
                let key = format!("{prefix}/{}", uuid::Uuid::new_v4().simple());
                diesel::insert_into(stored_files::table)
                    .values((
                        stored_files::object_key.eq(&key),
                        stored_files::sha256.eq(&media.object.hash),
                        stored_files::byte_count.eq(media.object.bytes),
                    ))
                    .execute(conn)
                    .await?;
                diesel::delete(
                    media_deletions::table.filter(media_deletions::sha256.eq(&media.object.hash)),
                )
                .execute(conn)
                .await?;
                match role {
                    dto::MediaRole::Logo => {
                        diesel::update(
                            software_table::table.filter(software_table::id.eq(before.id)),
                        )
                        .set((
                            software_table::logo_key.eq(Some(key.clone())),
                            software_table::updated_at.eq(now.into_sql::<Timestamp>()),
                        ))
                        .execute(conn)
                        .await?;
                        diesel::update(
                            state_table::table.filter(state_table::software_id.eq(before.id)),
                        )
                        .set(state_table::logo_metadata.eq(metadata.clone()))
                        .execute(conn)
                        .await?;
                    }
                    dto::MediaRole::Header => {
                        diesel::update(
                            state_table::table.filter(state_table::software_id.eq(before.id)),
                        )
                        .set((
                            state_table::header_key.eq(Some(key.clone())),
                            state_table::header_metadata.eq(metadata.clone()),
                        ))
                        .execute(conn)
                        .await?;
                        diesel::update(
                            software_table::table.filter(software_table::id.eq(before.id)),
                        )
                        .set(software_table::updated_at.eq(now.into_sql::<Timestamp>()))
                        .execute(conn)
                        .await?;
                    }
                }
                audit_after.insert(
                    match role {
                        dto::MediaRole::Logo => "logo",
                        dto::MediaRole::Header => "header",
                    }
                    .into(),
                    json!({"present":true,"mime":media.mime,"bytes":media.object.bytes}),
                );
            }
            if !changed {
                return software(conn, &name).await;
            }
            if before.revision == 0 {
                diesel::insert_into(edits_table::table)
                    .values((
                        edits_table::software_id.eq(before.id),
                        edits_table::revision.eq(0_i64),
                        edits_table::action.eq("baseline"),
                        edits_table::summary.eq("기존 카탈로그"),
                        edits_table::snapshot.eq(before.snapshot.clone()),
                    ))
                    .execute(conn)
                    .await?;
            }
            diesel::update(state_table::table.filter(state_table::software_id.eq(before.id)))
                .set(state_table::revision.eq(state_table::revision + 1_i64))
                .execute(conn)
                .await?;
            let after = row(conn, &name, false).await?;
            operator_audit(
                conn,
                before.id,
                after.revision,
                "media_import",
                "operator software media import",
                &json!({}),
                &Value::Object(audit_after),
            )
            .await?;
            if !old_keys.is_empty() {
                crate::backend::db::media_cleanup::retire_keys(conn, &old_keys)
                    .await
                    .map_err(|_| Error::Unavailable)?;
            }
            software(conn, &name).await
        })
        .await;
    drop(mutation);
    result
}
