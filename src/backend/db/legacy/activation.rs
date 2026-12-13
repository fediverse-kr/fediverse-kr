//! Approval changes one row in the renamed copy, never the snapshot or traffic.
use super::*;
use crate::backend::{
    activation::{Error as ActivationError, Report, Request},
    storage::{ObjectRef, ObjectStore},
};

fn import_error(error: Error) -> ActivationError {
    match error {
        Error::Connection => ActivationError::Connection,
        Error::Database => ActivationError::Database,
        _ => ActivationError::Inventory,
    }
}
impl From<diesel::result::Error> for ActivationError {
    fn from(_: diesel::result::Error) -> Self {
        Self::Database
    }
}

use diesel::dsl::{max, min};
pub(super) async fn runtime_permitted(
    conn: &mut AsyncPgConnection,
    origin: Option<&str>,
) -> Result<bool, Error> {
    let Some(origin) = origin else {
        return Ok(false);
    };
    if !flag(
        conn,
        "SELECT to_regclass('public.legacy_runtime_activation') IS NOT NULL AS value",
    )
    .await?
    {
        return Ok(false);
    }
    let approved = approvals::table
        .inner_join(imports::table.on(imports::singleton.eq(approvals::singleton)))
        .filter(approvals::format_version.eq(1))
        .filter(imports::format_version.eq(1))
        .filter(imports::state.eq("quarantined"))
        .filter(approvals::source_fingerprint.eq(imports::source_fingerprint))
        .filter(approvals::database_name.eq(current_database()))
        .filter(approvals::public_origin.eq(origin));
    let (total, matched) =
        diesel::select((imports::table.count().single_value(), exists(approved)))
            .get_result::<(Option<i64>, bool)>(conn)
            .await?;
    Ok(total == Some(1) && matched)
}

pub(crate) async fn activate_legacy(request: &Request) -> Result<Report, ActivationError> {
    crate::backend::activation::validate(&request.source, &request.target, &request.origin)?;
    let mut target = private_import_connection(&request.target)
        .await
        .map_err(import_error)?;
    // Serialize with import / preservation and with competing activation calls.
    target.batch_execute("SET statement_timeout='60s'; SET lock_timeout='60s'; SELECT pg_advisory_lock(6810476213302)").await?;
    let available = tables(&mut target).await.map_err(import_error)?;
    if !available.contains("legacy_import_state")
        || available
            .iter()
            .any(|t| !TARGET_TABLES.contains(&t.as_str()))
    {
        return Err(ActivationError::Inventory);
    }
    if !quarantined(&mut target).await? {
        return Err(ActivationError::Inventory);
    }
    Database::migrate(&request.target)
        .await
        .map_err(|_| ActivationError::Database)?;
    target.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ; SET LOCAL TIME ZONE 'UTC'; SET LOCAL idle_in_transaction_session_timeout='120s'; SET LOCAL search_path=pg_catalog,public;").await?;
    let result = async {
        // All names are fixed schema constants. Prevent writes between the
        // source/projection/file checks and recording approval, not just other CLIs.
        target
            .batch_execute(&format!(
                "LOCK TABLE {} IN SHARE ROW EXCLUSIVE MODE",
                TARGET_TABLES
                    .iter()
                    .map(|t| format!("public.{t}"))
                    .collect::<Vec<_>>()
                    .join(",")
            ))
            .await?;
        let old = approvals::table
            .find(true)
            .select((approvals::asset_objects, approvals::asset_bytes))
            .first::<(i64, i64)>(&mut target)
            .await
            .optional()?;
        if let Some((asset_objects, asset_bytes)) = old {
            if !runtime_permitted(&mut target, Some(&request.origin))
                .await
                .map_err(import_error)?
            {
                return Err(ActivationError::Conflict);
            }
            // A retry after COMMIT may find legitimate new runtime writes. Do
            // not overwrite them or pretend the old snapshot was revalidated.
            return Ok(Report {
                outcome: "already_activated",
                runtime_enabled: true,
                validated_now: false,
                asset_objects,
                asset_bytes,
            });
        }
        let mut source = private_import_connection(&request.source)
            .await
            .map_err(import_error)?;
        source.batch_execute(BEGIN_SNAPSHOT).await?;
        let source_tables = tables(&mut source).await.map_err(import_error)?;
        if TABLES.iter().any(|m| !source_tables.contains(m.source))
            || source_tables
                .iter()
                .any(|t| !TABLES.iter().any(|m| m.source == t) && !EXCLUDED.contains(&t.as_str()))
        {
            return Err(ActivationError::Inventory);
        }
        let mut digest = Sha256::new();
        for mapping in TABLES {
            if columns(&mut source, mapping.source)
                .await
                .map_err(import_error)?
                != columns(&mut target, mapping.target)
                    .await
                    .map_err(import_error)?
            {
                return Err(ActivationError::Inventory);
            }
            transfer_table(&mut source, &mut target, mapping, false, &mut digest)
                .await
                .map_err(import_error)?;
        }
        source.batch_execute("ROLLBACK").await?;
        let fingerprint = format!("{:x}", digest.finalize());
        let expected = imports::table
            .find(true)
            .select(imports::source_fingerprint)
            .first::<String>(&mut target)
            .await?;
        if fingerprint != expected {
            return Err(ActivationError::Inventory);
        }
        validate_key(&mut target).await.map_err(import_error)?;
        if manifests::table
            .count()
            .get_result::<i64>(&mut target)
            .await?
            != 1
        {
            return Err(ActivationError::Files);
        }
        // Reuses the full retained/projection/hash/byte verification. The helper
        // does not commit, so these checks and approval share the same locks.
        let files = assets::preserve_transaction(&mut target, &request.paths, false)
            .await
            .map_err(|_| ActivationError::Files)?;
        if request.apply {
            diesel::insert_into(approvals::table)
                .values((
                    approvals::singleton.eq(true),
                    approvals::format_version.eq(1),
                    approvals::source_fingerprint.eq(&fingerprint),
                    approvals::database_name.eq(current_database()),
                    approvals::public_origin.eq(&request.origin),
                    approvals::asset_objects.eq(files.objects),
                    approvals::asset_bytes.eq(files.bytes),
                ))
                .execute(&mut target)
                .await?;
        }
        Ok(Report {
            outcome: if request.apply {
                "activated"
            } else {
                "verified_not_activated"
            },
            runtime_enabled: request.apply,
            validated_now: true,
            asset_objects: files.objects,
            asset_bytes: files.bytes,
        })
    }
    .await;
    match &result {
        Ok(report) if request.apply && report.outcome == "activated" => {
            target.batch_execute("COMMIT").await?
        }
        _ => target.batch_execute("ROLLBACK").await?,
    }
    result
}

impl Database {
    /// Activated deployments must mount the actual current store before serving.
    /// Validate current mappings, not historical totals (later deletions are valid).
    pub(crate) async fn verify_activated_store(
        &self,
        store: Option<&ObjectStore>,
    ) -> Result<(), super::super::StoreError> {
        use super::super::StoreError;
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        if !diesel::select(exists(approvals::table.select(approvals::singleton)))
            .get_result::<bool>(&mut conn)
            .await?
        {
            return Ok(());
        }
        if store.is_none()
            && diesel::select(exists(
                super::super::schema::media_deletions::table
                    .select(super::super::schema::media_deletions::sha256),
            ))
            .get_result::<bool>(&mut conn)
            .await?
        {
            return Err(StoreError);
        }
        let conflicting_sizes = files::table
            .group_by(files::sha256)
            .having(min(files::byte_count).ne(max(files::byte_count)))
            .select(files::sha256);
        if diesel::select(exists(conflicting_sizes))
            .get_result::<bool>(&mut conn)
            .await?
        {
            return Err(StoreError);
        }
        let mut cursor = String::new();
        loop {
            let page = files::table
                .filter(files::sha256.gt(&cursor))
                .group_by(files::sha256)
                .order(files::sha256)
                .limit(PAGE_SIZE)
                .select((files::sha256, min(files::byte_count).assume_not_null()))
                .load::<(String, i64)>(&mut conn)
                .await?;
            if page.is_empty() {
                return Ok(());
            }
            let store = store.ok_or(StoreError)?;
            for (hash, bytes) in page {
                let object = ObjectRef { hash, bytes };
                store.read(&object).await.map_err(|_| StoreError)?;
                cursor = object.hash;
            }
        }
    }
}
