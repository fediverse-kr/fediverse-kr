//! Explicit Fs -> configured S3 cutover. Never deletes the preservation source.
//! Run after the old writer has stopped, before the new HTTP/workers start.
use super::{
    db::StoreError,
    storage::{Backend, Error, ObjectStore},
};
#[derive(serde::Serialize)]
pub(crate) struct Report {
    dry_run: bool,
    objects: usize,
    already_present: usize,
    copied: usize,
    source_preserved: bool,
}

pub(crate) async fn run(dry_run: bool) -> Result<Report, &'static str> {
    let destination = ObjectStore::from_env()?.ok_or("Configured S3 storage required")?;
    if destination.backend != Backend::S3 {
        return Err("Media cutover requires the configured S3 backend; Fs is not a destination");
    }
    let source = ObjectStore::open(&destination.root)
        .map_err(|_| "Existing local preservation directory is unavailable")?;
    // Normal application initialization verifies the destination before serving.
    // This explicit offline command must populate that destination first; it
    // never starts HTTP/workers or initializes/changes the signing identity.
    let config = super::settings::Config::from_env()?;
    config.migrate().await?;
    let db = config.connect().await?;
    // Same cross-process lock used by web mutations and GC; no reverse lock order.
    let mutation = destination
        .try_mutation()
        .map_err(|_| "Media cutover lock unavailable")?;
    let result = db
        .with_cutover_inventory(|rows| async {
            let total = rows.len();
            let mut missing = Vec::new();
            let mut previous = None;
            // Verify every referenced object before the first publication. Already
            // migrated objects need no local copy, including new S3-only uploads.
            for object in rows {
                if previous.as_ref() == Some(&object.hash) {
                    return Err(StoreError);
                }
                previous = Some(object.hash.clone());
                match destination.read(&object).await {
                    Ok(_) => {}
                    Err(Error::Missing) => {
                        source.read(&object).await.map_err(|_| StoreError)?;
                        missing.push(object);
                    }
                    Err(_) => return Err(StoreError),
                }
            }
            let count = missing.len();
            if !dry_run {
                for object in missing {
                    let bytes = source.read(&object).await.map_err(|_| StoreError)?;
                    mutation
                        .publish(object.clone(), bytes)
                        .await
                        .map_err(|_| StoreError)?;
                    destination.read(&object).await.map_err(|_| StoreError)?;
                }
            }
            Ok(Report {
                dry_run,
                objects: total,
                already_present: total - count,
                copied: if dry_run { 0 } else { count },
                source_preserved: true,
            })
        })
        .await
        .map_err(|_| "Media cutover verification failed; local originals were preserved");
    drop(mutation);
    result
}
