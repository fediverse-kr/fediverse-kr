//! Phoenix recent_health_checks(server_id, 48), with one visibility snapshot.
use super::*;
use crate::directory::health::{Check, History, HISTORY_LIMIT};

use super::super::schema::directory_health_checks as checks;
#[derive(Queryable)]
struct Row {
    checked_at: Option<DateTime<Utc>>,
    alive: Option<bool>,
    response_ms: Option<i32>,
}
impl Database {
    pub async fn public_health_history(&self, domain: &str) -> Result<Option<History>, StoreError> {
        if domain.is_empty() || domain.len() > 253 || domain.chars().any(char::is_control) {
            return Err(StoreError);
        }
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        // A LEFT JOIN distinguishes a visible site with zero checks from a hidden
        // or nonexistent site. No second visibility query or remote HTTP call.
        // Domain is unique: take the newest window in SQL, reverse only that bounded page.
        let rows = sites::table
            .left_join(checks::table.on(checks::site_id.eq(sites::id).and(
                checks::is_alive.or(checks::status_code.is_null()).or(
                    checks::status_code.ne_all([
                        Some(401),
                        Some(403),
                        Some(407),
                        Some(429),
                        Some(451),
                    ]),
                ),
            )))
            .filter(sites::domain.eq(domain))
            .filter(sites::is_hidden.eq(false))
            .filter(sites::is_force_hidden.eq(false))
            .order((checks::checked_at.desc(), checks::job_id.desc()))
            .limit(HISTORY_LIMIT as i64)
            .select((
                checks::checked_at.nullable(),
                checks::is_alive.nullable(),
                checks::response_time_ms.nullable(),
            ))
            .load::<Row>(&mut conn)
            .await?;
        if rows.is_empty() {
            return Ok(None);
        }
        let mut checks = Vec::new();
        for row in rows.into_iter().rev() {
            let Some(at) = row.checked_at else {
                continue;
            };
            checks.push(Check {
                checked_at: at.to_rfc3339(),
                checked_at_kst: at
                    .with_timezone(&chrono::FixedOffset::east_opt(9 * 3600).expect("KST offset"))
                    .format("%Y-%m-%d %H:%M:%S")
                    .to_string(),
                alive: row.alive.ok_or(StoreError)?,
                response_ms: row.response_ms.filter(|ms| *ms >= 0),
            });
        }
        Ok(Some(History {
            preview: false,
            checks,
        }))
    }
}

#[cfg(test)]
mod tests;
