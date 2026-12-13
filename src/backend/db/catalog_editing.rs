//! Member -> session -> catalog row -> revision locks. No remote IO in a write.
use super::{members::authorize_action, Database};
use crate::{
    backend::{
        auth::AuthenticatedSession,
        catalog_editing::{self as domain, Error, ValidatedEdit},
        db::schema::{
            catalog_categories as category_table, catalog_software as software_table,
            catalog_software_edits as edits_table, catalog_software_state as state_table,
        },
    },
    directory::catalog_editing::{EditableSoftware, History, Revision, SoftwareEdit},
};
use chrono::{DateTime, SecondsFormat, Utc};
use diesel::{
    dsl::now,
    pg::expression::extensions::IntervalDsl,
    prelude::*,
    sql_types::{BigInt, Bool, Jsonb, Text, Timestamp, Timestamptz},
};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use serde_json::Value;
mod moderation;
#[cfg(test)]
use diesel::sql_types::{Array, Uuid as SqlUuid};
#[cfg(test)]
#[derive(QueryableByName)]
struct Flag {
    #[diesel(sql_type=Bool)]
    value: bool,
}
impl From<diesel::result::Error> for Error {
    fn from(_: diesel::result::Error) -> Self {
        Self::Unavailable
    }
}

const EDIT: &str="jsonb_build_object('display_name',s.display_name,'family',coalesce(s.family,''),'description',coalesce(s.description,''),'tech_stack',coalesce(s.tech_stack,''),'website_url',coalesce(s.website_url,''),'categories',ARRAY(SELECT v FROM unnest(CASE WHEN cardinality(s.categories)>0 THEN s.categories ELSE ARRAY[s.category_tag] END) v WHERE v IS NOT NULL),'features',ARRAY(SELECT v FROM unnest(s.features) v WHERE v IS NOT NULL))";
#[derive(QueryableByName)]
struct Row {
    #[diesel(sql_type=BigInt)]
    id: i64,
    #[diesel(sql_type=Text)]
    name: String,
    #[diesel(sql_type=BigInt)]
    revision: i64,
    #[diesel(sql_type=Bool)]
    locked: bool,
    #[diesel(sql_type=Jsonb)]
    edit: Value,
    #[diesel(sql_type=Jsonb)]
    snapshot: Value,
}
impl Row {
    fn dto(&self) -> Result<EditableSoftware, Error> {
        Ok(EditableSoftware {
            name: self.name.clone(),
            revision: self.revision,
            locked: self.locked,
            edit: serde_json::from_value(self.edit.clone()).map_err(|_| Error::Unavailable)?,
        })
    }
}
async fn row(conn: &mut AsyncPgConnection, name: &str, lock: bool) -> Result<Row, Error> {
    // Lock the editorial row first; state never locks in the opposite direction.
    if lock {
        software_table::table
            .filter(software_table::name.eq(name))
            .select(software_table::id)
            .for_update()
            .load::<i64>(conn)
            .await?;
    }
    diesel::sql_query(format!("SELECT s.id,s.name,coalesce(t.revision,0) AS revision,coalesce(t.locked,false) AS locked,{EDIT} AS edit,to_jsonb(s) AS snapshot FROM catalog_software s LEFT JOIN catalog_software_state t ON t.software_id=s.id WHERE s.name=$1 AND octet_length(to_jsonb(s)::text)<=1048576"))
        .bind::<Text,_>(name).get_result(conn).await.optional()?.ok_or(Error::Missing)
}
async fn writable(conn: &mut AsyncPgConnection, s: &AuthenticatedSession) -> Result<(), Error> {
    authorize_action(conn, s, false).await?;
    let n = edits_table::table
        .filter(edits_table::actor_id.eq(s.member.id))
        .filter(edits_table::created_at.gt(now.into_sql::<Timestamptz>() - 1.minutes()))
        .count()
        .get_result::<i64>(conn)
        .await?;
    if n >= 30 {
        return Err(Error::RateLimited);
    }
    Ok(())
}
async fn categories(
    conn: &mut AsyncPgConnection,
    edit: &SoftwareEdit,
    previous: Option<&SoftwareEdit>,
) -> Result<(), Error> {
    let need: Vec<_> = edit
        .categories
        .iter()
        .filter(|c| !previous.is_some_and(|p| p.categories.contains(c)))
        .cloned()
        .collect();
    let n = category_table::table
        .filter(category_table::name.eq_any(&need))
        .count()
        .get_result::<i64>(conn)
        .await?;
    if n != need.len() as i64 {
        return Err(Error::Invalid);
    }
    Ok(())
}
async fn save_fields(conn: &mut AsyncPgConnection, id: i64, e: &SoftwareEdit) -> Result<(), Error> {
    // Never accept logo storage keys, display order, or featured status from members.
    diesel::update(software_table::table.find(id))
        .set((
            software_table::display_name.eq(&e.display_name),
            software_table::family.eq((!e.family.is_empty()).then(|| e.family.clone())),
            software_table::description
                .eq((!e.description.is_empty()).then(|| e.description.clone())),
            software_table::categories.eq(Some(e.categories.clone())),
            software_table::category_tag.eq(e.categories.as_slice().first()),
            software_table::features.eq(Some(e.features.clone())),
            software_table::website_url
                .eq((!e.website_url.is_empty()).then(|| e.website_url.clone())),
            software_table::tech_stack.eq((!e.tech_stack.is_empty()).then(|| e.tech_stack.clone())),
            software_table::updated_at.eq(now.into_sql::<Timestamp>()),
        ))
        .execute(conn)
        .await?;
    Ok(())
}
async fn append(
    conn: &mut AsyncPgConnection,
    row: &Row,
    s: &AuthenticatedSession,
    action: &str,
    summary: &str,
) -> Result<(), Error> {
    diesel::insert_into(edits_table::table)
        .values((
            edits_table::software_id.eq(row.id),
            edits_table::revision.eq(row.revision),
            edits_table::actor_id.eq(Some(s.member.id)),
            edits_table::action.eq(action),
            edits_table::summary.eq(summary),
            edits_table::snapshot.eq(row.snapshot.clone()),
        ))
        .execute(conn)
        .await?;
    Ok(())
}
async fn edit_locked(
    conn: &mut AsyncPgConnection,
    s: &AuthenticatedSession,
    name: &str,
    revision: i64,
    value: &ValidatedEdit,
    action: &str,
    administrator: bool,
) -> Result<EditableSoftware, Error> {
    let before = row(conn, name, true).await?;
    diesel::insert_into(state_table::table)
        .values(state_table::software_id.eq(before.id))
        .on_conflict_do_nothing()
        .execute(conn)
        .await?;
    // Recheck state under its own lock, including operator intervention during IO.
    let state = state_table::table
        .filter(state_table::software_id.eq(before.id))
        .select(state_table::locked)
        .for_update()
        .first::<bool>(conn)
        .await?;
    if state && !administrator {
        return Err(Error::Locked);
    }
    if before.revision != revision {
        return Err(Error::Conflict);
    }
    let old = before.dto()?;
    categories(conn, &value.edit, Some(&old.edit)).await?;
    if old.edit == value.edit {
        return Ok(old);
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
    save_fields(conn, before.id, &value.edit).await?;
    diesel::update(state_table::table.filter(state_table::software_id.eq(before.id)))
        .set(state_table::revision.eq(state_table::revision + 1_i64))
        .execute(conn)
        .await?;
    let after = row(conn, name, false).await?;
    append(conn, &after, s, action, &value.summary).await?;
    after.dto()
}
impl Database {
    pub async fn catalog_kinds(&self) -> Result<crate::directory::catalog_editing::Kinds, Error> {
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        let mut rows = category_table::table
            .select((
                category_table::name,
                category_table::label,
                category_table::emoji,
            ))
            .order((category_table::display_order, category_table::name))
            .limit(201)
            .load::<(String, String, Option<String>)>(&mut conn)
            .await?;
        let truncated = rows.len() > 200;
        rows.truncate(200);
        Ok(crate::directory::catalog_editing::Kinds {
            truncated,
            items: rows
                .into_iter()
                .map(|(name, label, emoji)| crate::directory::Category {
                    name,
                    label: label.chars().take(200).collect(),
                    emoji: emoji.unwrap_or_default().chars().take(32).collect(),
                })
                .collect(),
        })
    }
    pub async fn editable_software(&self, name: &str) -> Result<EditableSoftware, Error> {
        domain::existing_name(name)?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        row(&mut conn, name, false).await?.dto()
    }
    pub async fn create_software(
        &self,
        s: &AuthenticatedSession,
        name: &str,
        value: &ValidatedEdit,
    ) -> Result<EditableSoftware, Error> {
        let name = domain::new_name(name)?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                writable(conn, s).await?;
                categories(conn, &value.edit, None).await?;
                // The imported bigint IDs have no sequence. Serialize only allocation,
                // preserving all original IDs and the offline importer schema contract.
                diesel::select(super::pg_advisory_xact_lock(6810476213309_i64))
                    .execute(conn)
                    .await?;
                let exists = software_table::table
                    .filter(super::lower(software_table::name).eq(super::lower(&name)))
                    .select(software_table::id)
                    .first::<i64>(conn)
                    .await
                    .optional()?
                    .is_some();
                if exists {
                    return Err(Error::Duplicate);
                }
                let next_id = software_table::table
                    .select(diesel::dsl::max(software_table::id))
                    .first::<Option<i64>>(conn)
                    .await?
                    .unwrap_or(0)
                    .max(0)
                    .checked_add(1)
                    .ok_or(Error::Invalid)?;
                let id = diesel::insert_into(software_table::table)
                    .values((
                        software_table::id.eq(next_id),
                        software_table::name.eq(&name),
                        software_table::display_name.eq(&value.edit.display_name),
                        software_table::categories.eq(Some(Vec::<String>::new())),
                        software_table::features.eq(Some(Vec::<String>::new())),
                        software_table::is_featured.eq(false),
                        software_table::display_order.eq(0_i32),
                        software_table::inserted_at.eq(now.into_sql::<Timestamp>()),
                        software_table::updated_at.eq(now.into_sql::<Timestamp>()),
                    ))
                    .returning(software_table::id)
                    .get_result::<i64>(conn)
                    .await?;
                save_fields(conn, id, &value.edit).await?;
                diesel::insert_into(state_table::table)
                    .values((
                        state_table::software_id.eq(id),
                        state_table::revision.eq(1_i64),
                    ))
                    .execute(conn)
                    .await?;
                let after = row(conn, &name, false).await?;
                append(conn, &after, s, "create", &value.summary).await?;
                after.dto()
            })
            .await
    }
    pub async fn edit_software(
        &self,
        s: &AuthenticatedSession,
        name: &str,
        revision: i64,
        value: &ValidatedEdit,
    ) -> Result<EditableSoftware, Error> {
        domain::existing_name(name)?;
        if revision < 0 {
            return Err(Error::Invalid);
        }
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                writable(conn, s).await?;
                edit_locked(conn, s, name, revision, value, "edit", false).await
            })
            .await
    }
    pub async fn software_revision(
        &self,
        name: &str,
        revision: i64,
    ) -> Result<SoftwareEdit, Error> {
        domain::existing_name(name)?;
        if revision < 0 {
            return Err(Error::Invalid);
        }
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        revision_edit(&mut conn, name, revision).await
    }
    pub async fn restore_software(
        &self,
        s: &AuthenticatedSession,
        name: &str,
        current: i64,
        restore: i64,
        summary: String,
    ) -> Result<EditableSoftware, Error> {
        domain::existing_name(name)?;
        if current < 0 || restore < 0 || current == restore {
            return Err(Error::Invalid);
        }
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                writable(conn, s).await?;
                let old = revision_edit(conn, name, restore).await?;
                let value = domain::validate(old, summary)?;
                edit_locked(conn, s, name, current, &value, "restore", false).await
            })
            .await
    }
    pub async fn software_history(&self, name: &str, page: u32) -> Result<History, Error> {
        domain::existing_name(name)?;
        if page > 10_000 {
            return Err(Error::Invalid);
        }
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        #[derive(Queryable)]
        struct Item {
            revision: i64,
            action: String,
            summary: String,
            created_at: DateTime<Utc>,
        }
        (&mut *conn)
            .build_transaction()
            .repeatable_read()
            .read_only()
            .run(async move |conn| {
                let current = row(conn, name, false).await?;
                let mut entries = edits_table::table
                    .filter(edits_table::software_id.eq(current.id))
                    .select((
                        edits_table::revision,
                        edits_table::action,
                        edits_table::summary,
                        edits_table::created_at,
                    ))
                    .order(edits_table::revision.desc())
                    .limit(21)
                    .offset(i64::from(page) * 20)
                    .load::<Item>(conn)
                    .await?;
                let has_next = entries.len() > 20;
                entries.truncate(20);
                Ok(History {
                    name: name.into(),
                    current_revision: current.revision,
                    locked: current.locked,
                    page,
                    has_next,
                    entries: entries
                        .into_iter()
                        .map(|r| Revision {
                            revision: r.revision,
                            action: r.action,
                            summary: r.summary,
                            created_at: r.created_at.to_rfc3339_opts(SecondsFormat::Secs, true),
                        })
                        .collect(),
                })
            })
            .await
    }
}
async fn revision_edit(
    conn: &mut AsyncPgConnection,
    name: &str,
    revision: i64,
) -> Result<SoftwareEdit, Error> {
    #[derive(QueryableByName)]
    struct ValueRow {
        #[diesel(sql_type=Jsonb)]
        edit: Value,
    }
    let value=diesel::sql_query(format!("SELECT {EDIT} AS edit FROM catalog_software_edits e JOIN catalog_software live ON live.id=e.software_id CROSS JOIN LATERAL jsonb_populate_record(NULL::catalog_software,e.snapshot) s WHERE live.name=$1 AND e.revision=$2"))
        .bind::<Text,_>(name).bind::<BigInt,_>(revision).get_result::<ValueRow>(conn).await.optional()?.ok_or(Error::Missing)?;
    serde_json::from_value(value.edit).map_err(|_| Error::Unavailable)
}
#[cfg(test)]
mod tests;
