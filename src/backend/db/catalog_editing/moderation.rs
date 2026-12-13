//! Gate -> member/session -> software/category -> revision. No remote IO.
use super::*;
use crate::backend::db::{left_text, lower, revision_or_zero, strpos, text_or};
use crate::{
    backend::{
        catalog_moderation as policy,
        db::schema::{
            catalog_admin_events as admin_events_table, catalog_categories as category_table,
            catalog_category_state as category_state_table, catalog_software as software_table,
            catalog_software_edits as edits_table, catalog_software_state as state_table,
        },
    },
    moderation::catalog as dto,
};
use diesel::{
    dsl::now, pg::expression::extensions::IntervalDsl, sql_types::Jsonb, upsert::excluded,
};
use serde_json::{json, Value};
mod logo;

impl From<crate::backend::moderation::Error> for Error {
    fn from(e: crate::backend::moderation::Error) -> Self {
        use crate::backend::moderation::Error as M;
        match e {
            M::Auth(e) => Self::Auth(e),
            M::Forbidden => Self::Forbidden,
            _ => Self::Unavailable,
        }
    }
}
async fn admin(
    conn: &mut AsyncPgConnection,
    s: &AuthenticatedSession,
    fresh: bool,
) -> Result<(), Error> {
    super::super::moderation::gate(conn).await?;
    super::super::moderation::authorize(conn, s, fresh).await?;
    Ok(())
}
#[derive(Queryable)]
struct SoftwareRow {
    name: String,
    display_name: String,
    revision: i64,
    locked: bool,
    brand_color: Option<String>,
    color_truncated: bool,
    featured: bool,
    display_order: i32,
    logo_available: bool,
    header_available: bool,
    logo_metadata: Option<String>,
    header_metadata: Option<String>,
}
impl From<SoftwareRow> for dto::Software {
    fn from(r: SoftwareRow) -> Self {
        let metadata = |value: Option<String>| {
            value
                .and_then(|value| serde_json::from_str(&value).ok())
                .unwrap_or_default()
        };
        let logo = r.logo_available.then(|| crate::directory::SoftwareMedia {
            url: format!("/api/public/software-logo/{}?v={}", r.name, r.revision),
            metadata: metadata(r.logo_metadata),
        });
        let header = r.header_available.then(|| crate::directory::SoftwareMedia {
            url: format!("/api/public/software-header/{}?v={}", r.name, r.revision),
            metadata: metadata(r.header_metadata),
        });
        Self {
            name: r.name,
            display_name: r.display_name,
            revision: r.revision,
            locked: r.locked,
            brand_color: r.brand_color,
            color_truncated: r.color_truncated,
            featured: r.featured,
            display_order: r.display_order,
            logo_available: r.logo_available,
            logo,
            header,
        }
    }
}
enum SoftwareSelection<'a> {
    One(&'a str),
    Page {
        query: &'a str,
        locked: bool,
        page: u32,
    },
}
async fn software_rows(
    conn: &mut AsyncPgConnection,
    selection: SoftwareSelection<'_>,
) -> Result<Vec<SoftwareRow>, Error> {
    use crate::backend::db::{char_length, jsonb_text, schema::stored_files as files};
    use diesel::dsl::exists;
    use software_table as sw;
    use state_table as state;
    let logo = files::table
        .filter(files::object_key.nullable().eq(sw::logo_key))
        .filter(
            sw::logo_key
                .like("software-logos/%")
                .or(sw::logo_key.like("software/%")),
        );
    let header = files::table
        .filter(
            files::object_key
                .nullable()
                .eq(state::header_key.nullable()),
        )
        .filter(state::header_key.nullable().like("software-headers/%"));
    let is_locked = state::locked.nullable().is_not_distinct_from(true);
    let mut rows = sw::table
        .left_join(state::table.on(state::software_id.eq(sw::id)))
        .select((
            sw::name,
            left_text(sw::display_name, 200),
            revision_or_zero(state::revision.nullable(), 0_i64),
            is_locked,
            left_text(sw::brand_color.assume_not_null(), 128).nullable(),
            char_length(text_or(sw::brand_color, "")).gt(128),
            sw::is_featured,
            sw::display_order,
            exists(logo),
            exists(header),
            left_text(jsonb_text(state::logo_metadata.assume_not_null()), 16384).nullable(),
            left_text(jsonb_text(state::header_metadata.assume_not_null()), 16384).nullable(),
        ))
        .into_boxed::<diesel::pg::Pg>();
    match selection {
        SoftwareSelection::One(name) => rows = rows.filter(sw::name.eq(name)).limit(1),
        SoftwareSelection::Page {
            query,
            locked,
            page,
        } => {
            if locked {
                rows = rows.filter(is_locked);
            }
            if !query.is_empty() {
                rows = rows.filter(
                    strpos(lower(sw::name), lower(query)).gt(0).or(strpos(
                        lower(sw::display_name),
                        lower(query),
                    )
                    .gt(0)),
                );
            }
            rows = rows
                .order((sw::display_order, lower(sw::display_name), sw::name))
                .limit(25)
                .offset(i64::from(page) * 24);
        }
    }
    Ok(rows.load(conn).await?)
}
async fn software(conn: &mut AsyncPgConnection, name: &str) -> Result<dto::Software, Error> {
    software_rows(conn, SoftwareSelection::One(name))
        .await?
        .pop()
        .map(Into::into)
        .ok_or(Error::Missing)
}
async fn audit(
    conn: &mut AsyncPgConnection,
    s: &AuthenticatedSession,
    ids: (Option<i64>, Option<i64>),
    revision: i64,
    action: &str,
    note: &str,
    before: &Value,
    after: &Value,
) -> Result<(), Error> {
    diesel::insert_into(admin_events_table::table)
        .values((
            admin_events_table::software_id.eq(ids.0),
            admin_events_table::category_id.eq(ids.1),
            admin_events_table::revision.eq(revision),
            admin_events_table::actor_id.eq(Some(s.member.id)),
            admin_events_table::action.eq(action),
            admin_events_table::note.eq(note),
            admin_events_table::before_value.eq(before.clone()),
            admin_events_table::after_value.eq(after.clone()),
        ))
        .execute(conn)
        .await?;
    Ok(())
}
#[derive(QueryableByName)]
struct CategoryRow {
    #[diesel(sql_type=BigInt)]
    id: i64,
    #[diesel(sql_type=Text)]
    name: String,
    #[diesel(sql_type=BigInt)]
    revision: i64,
    #[diesel(sql_type=Jsonb)]
    snapshot: Value,
}
const CATEGORY:&str="SELECT c.id,c.name,coalesce(t.revision,0) AS revision,to_jsonb(c) AS snapshot FROM catalog_categories c LEFT JOIN catalog_category_state t ON t.category_id=c.id";
impl CategoryRow {
    fn dto(&self) -> Result<dto::Category, Error> {
        let v = &self.snapshot;
        Ok(dto::Category {
            name: self.name.clone(),
            revision: self.revision,
            edit: dto::CategoryEdit {
                label: v["label"].as_str().ok_or(Error::Unavailable)?.into(),
                emoji: v["emoji"].as_str().unwrap_or("").into(),
                display_order: v["display_order"]
                    .as_i64()
                    .ok_or(Error::Unavailable)?
                    .try_into()
                    .map_err(|_| Error::Unavailable)?,
            },
        })
    }
}
async fn category(conn: &mut AsyncPgConnection, name: &str) -> Result<CategoryRow, Error> {
    diesel::sql_query(format!(
        "{CATEGORY} WHERE c.name=$1 AND octet_length(to_jsonb(c)::text)<=1048576"
    ))
    .bind::<Text, _>(name)
    .get_result(conn)
    .await
    .optional()?
    .ok_or(Error::Missing)
}
impl Database {
    pub async fn moderation_software_list(
        &self,
        s: &AuthenticatedSession,
        query: &str,
        locked: bool,
        page: u32,
    ) -> Result<dto::SoftwarePage, Error> {
        policy::query(query, page)?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                admin(conn, s, false).await?;
                let mut items = software_rows(
                    conn,
                    SoftwareSelection::Page {
                        query,
                        locked,
                        page,
                    },
                )
                .await?;
                let has_next = items.len() > 24;
                items.truncate(24);
                Ok(dto::SoftwarePage {
                    items: items.into_iter().map(Into::into).collect(),
                    page,
                    has_next,
                })
            })
            .await
    }
    pub async fn moderation_software(
        &self,
        s: &AuthenticatedSession,
        name: &str,
    ) -> Result<dto::Software, Error> {
        domain::existing_name(name)?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                admin(conn, s, false).await?;
                software(conn, name).await
            })
            .await
    }
    pub async fn moderation_software_editable(
        &self,
        s: &AuthenticatedSession,
        name: &str,
    ) -> Result<EditableSoftware, Error> {
        domain::existing_name(name)?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                admin(conn, s, false).await?;
                row(conn, name, false).await?.dto()
            })
            .await
    }
    pub async fn moderation_software_save(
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
                admin(conn, s, true).await?;
                writable(conn, s).await?;
                edit_locked(conn, s, name, revision, value, "admin_edit", true).await
            })
            .await
    }
    pub async fn moderate_software(
        &self,
        s: &AuthenticatedSession,
        request: dto::Request,
    ) -> Result<dto::Software, Error> {
        let r = policy::software(request)?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                admin(conn, s, true).await?;
                writable(conn, s).await?;
                let before = row(conn, &r.name, true).await?;
                if before.revision != r.revision {
                    return Err(Error::Conflict);
                }
                let snap = before.snapshot.clone();
                let (action, old, new) = match &r.action {
                    dto::Action::Locked(v) => ("locked", json!(before.locked), json!(v)),
                    dto::Action::BrandColor(v) => {
                        ("brand_color", snap["brand_color"].clone(), json!(v))
                    }
                    dto::Action::Featured(v) => ("featured", snap["is_featured"].clone(), json!(v)),
                    dto::Action::DisplayOrder(v) => {
                        ("display_order", snap["display_order"].clone(), json!(v))
                    }
                };
                if old == new {
                    return software(conn, &r.name).await;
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
                diesel::insert_into(state_table::table)
                    .values(state_table::software_id.eq(before.id))
                    .on_conflict_do_nothing()
                    .execute(conn)
                    .await?;
                match &r.action {
                    dto::Action::Locked(v) => {
                        diesel::update(
                            state_table::table.filter(state_table::software_id.eq(before.id)),
                        )
                        .set(state_table::locked.eq(v))
                        .execute(conn)
                        .await?;
                    }
                    dto::Action::BrandColor(v) => {
                        diesel::update(
                            software_table::table.filter(software_table::id.eq(before.id)),
                        )
                        .set(software_table::brand_color.eq(v))
                        .execute(conn)
                        .await?;
                    }
                    dto::Action::Featured(v) => {
                        diesel::update(
                            software_table::table.filter(software_table::id.eq(before.id)),
                        )
                        .set(software_table::is_featured.eq(v))
                        .execute(conn)
                        .await?;
                    }
                    dto::Action::DisplayOrder(v) => {
                        diesel::update(
                            software_table::table.filter(software_table::id.eq(before.id)),
                        )
                        .set(software_table::display_order.eq(v))
                        .execute(conn)
                        .await?;
                    }
                }
                diesel::update(state_table::table.filter(state_table::software_id.eq(before.id)))
                    .set(state_table::revision.eq(state_table::revision + 1_i64))
                    .execute(conn)
                    .await?;
                diesel::update(software_table::table.filter(software_table::id.eq(before.id)))
                    .set(software_table::updated_at.eq(now.into_sql::<Timestamp>()))
                    .execute(conn)
                    .await?;
                let after = row(conn, &r.name, false).await?;
                append(conn, &after, s, "admin_settings", r.action.label()).await?;
                audit(
                    conn,
                    s,
                    (Some(before.id), None),
                    after.revision,
                    action,
                    &r.note,
                    &old,
                    &new,
                )
                .await?;
                software(conn, &r.name).await
            })
            .await
    }
    pub async fn moderation_categories(
        &self,
        s: &AuthenticatedSession,
        query: &str,
        page: u32,
    ) -> Result<dto::CategoryPage, Error> {
        policy::query(query, page)?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                admin(conn, s, false).await?;
                // List fields are bounded; editing reads the complete row separately.
                use category_state_table as state;
                use category_table as c;
                let mut rows = c::table
                    .left_join(state::table.on(state::category_id.eq(c::id)))
                    .select((
                        c::name,
                        revision_or_zero(state::revision.nullable(), 0_i64),
                        left_text(c::label, 200),
                        left_text(text_or(c::emoji, ""), 32),
                        c::display_order,
                    ))
                    .order((c::display_order, c::name))
                    .limit(25)
                    .offset(i64::from(page) * 24)
                    .into_boxed();
                if !query.is_empty() {
                    rows = rows.filter(
                        strpos(lower(c::name), lower(query)).gt(0).or(strpos(
                            lower(c::label),
                            lower(query),
                        )
                        .gt(0)),
                    );
                }
                let mut rows = rows
                    .load::<(String, i64, String, String, i32)>(conn)
                    .await?;
                let has_next = rows.len() > 24;
                rows.truncate(24);
                let items = rows
                    .into_iter()
                    .map(
                        |(name, revision, label, emoji, display_order)| dto::Category {
                            name,
                            revision,
                            edit: dto::CategoryEdit {
                                label,
                                emoji,
                                display_order,
                            },
                        },
                    )
                    .collect();
                Ok(dto::CategoryPage {
                    items,
                    page,
                    has_next,
                })
            })
            .await
    }
    pub async fn moderation_category(
        &self,
        s: &AuthenticatedSession,
        name: &str,
    ) -> Result<dto::Category, Error> {
        domain::existing_name(name)?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                admin(conn, s, false).await?;
                category(conn, name).await?.dto()
            })
            .await
    }
    pub async fn moderate_category(
        &self,
        s: &AuthenticatedSession,
        request: dto::CategoryRequest,
    ) -> Result<dto::Category, Error> {
        let r = policy::category(request)?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                admin(conn, s, true).await?;
                let count = admin_events_table::table
                    .filter(admin_events_table::actor_id.eq(s.member.id))
                    .filter(
                        admin_events_table::created_at
                            .gt(now.into_sql::<Timestamptz>() - 1.minutes()),
                    )
                    .count()
                    .get_result::<i64>(conn)
                    .await?;
                if count >= 30 {
                    return Err(Error::RateLimited);
                }
                let (id, revision, before, action) = if let Some(revision) = r.revision {
                    category_table::table
                        .filter(category_table::name.eq(&r.name))
                        .select(category_table::id)
                        .for_update()
                        .load::<i64>(conn)
                        .await?;
                    let before = category(conn, &r.name).await?;
                    if before.revision != revision {
                        return Err(Error::Conflict);
                    }
                    if before.dto()?.edit == r.edit {
                        return before.dto();
                    }
                    (
                        before.id,
                        revision.checked_add(1).ok_or(Error::Invalid)?,
                        before.snapshot.clone(),
                        "category_edit",
                    )
                } else {
                    // Imported IDs have no sequence; never rename an existing kind.
                    diesel::select(super::super::pg_advisory_xact_lock(6810476213316_i64))
                        .execute(conn)
                        .await?;
                    let exists = category_table::table
                        .filter(
                            super::super::lower(category_table::name)
                                .eq(super::super::lower(&r.name)),
                        )
                        .select(category_table::id)
                        .first::<i64>(conn)
                        .await
                        .optional()?
                        .is_some();
                    if exists {
                        return Err(Error::Duplicate);
                    }
                    let next_id = category_table::table
                        .select(diesel::dsl::max(category_table::id))
                        .first::<Option<i64>>(conn)
                        .await?
                        .unwrap_or(0)
                        .max(0)
                        .checked_add(1)
                        .ok_or(Error::Invalid)?;
                    let id = diesel::insert_into(category_table::table)
                        .values((
                            category_table::id.eq(next_id),
                            category_table::name.eq(&r.name),
                            category_table::label.eq(&r.edit.label),
                            category_table::display_order.eq(0_i32),
                            category_table::inserted_at.eq(now.into_sql::<Timestamp>()),
                            category_table::updated_at.eq(now.into_sql::<Timestamp>()),
                        ))
                        .returning(category_table::id)
                        .get_result::<i64>(conn)
                        .await?;
                    (id, 1, Value::Null, "category_create")
                };
                diesel::update(category_table::table.filter(category_table::id.eq(id)))
                    .set((
                        category_table::label.eq(&r.edit.label),
                        category_table::emoji
                            .eq((!r.edit.emoji.is_empty()).then(|| r.edit.emoji.clone())),
                        category_table::display_order.eq(r.edit.display_order),
                        category_table::updated_at.eq(now.into_sql::<Timestamp>()),
                    ))
                    .execute(conn)
                    .await?;
                diesel::insert_into(category_state_table::table)
                    .values((
                        category_state_table::category_id.eq(id),
                        category_state_table::revision.eq(revision),
                    ))
                    .on_conflict(category_state_table::category_id)
                    .do_update()
                    .set(
                        category_state_table::revision.eq(excluded(category_state_table::revision)),
                    )
                    .execute(conn)
                    .await?;
                let after = category(conn, &r.name).await?;
                audit(
                    conn,
                    s,
                    (None, Some(id)),
                    revision,
                    action,
                    &r.note,
                    &before,
                    &after.snapshot,
                )
                .await?;
                after.dto()
            })
            .await
    }
    pub async fn moderation_catalog_history(
        &self,
        s: &AuthenticatedSession,
        name: &str,
        is_category: bool,
        page: u32,
    ) -> Result<dto::History, Error> {
        domain::existing_name(name)?;
        policy::query("", page)?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        #[derive(Queryable)]
        struct Entry {
            revision: i64,
            action: String,
            note: String,
            before: String,
            after: String,
            truncated: bool,
            created_at: DateTime<Utc>,
        }
        (&mut *conn)
            .transaction(async move |conn| {
                admin(conn, s, false).await?;
                use crate::backend::db::{char_length, jsonb_text, left_text};
                use admin_events_table as events;
                let before = jsonb_text(events::before_value);
                let after = jsonb_text(events::after_value);
                let mut query = events::table
                    .select((
                        events::revision,
                        events::action,
                        events::note,
                        left_text(before, 600),
                        left_text(after, 600),
                        char_length(before).gt(600).or(char_length(after).gt(600)),
                        events::created_at,
                    ))
                    .order(events::revision.desc())
                    .limit(21)
                    .offset(i64::from(page) * 20)
                    .into_boxed();
                query = if is_category {
                    query.filter(events::category_id.eq(category(conn, name).await?.id))
                } else {
                    query.filter(events::software_id.eq(row(conn, name, false).await?.id))
                };
                let mut items = query.load::<Entry>(conn).await?;
                let has_next = items.len() > 20;
                items.truncate(20);
                Ok(dto::History {
                    items: items
                        .into_iter()
                        .map(|e| dto::Event {
                            revision: e.revision,
                            action: e.action,
                            note: e.note,
                            before: e.before,
                            after: e.after,
                            truncated: e.truncated,
                            created_at: e.created_at.to_rfc3339_opts(SecondsFormat::Secs, true),
                        })
                        .collect(),
                    page,
                    has_next,
                })
            })
            .await
    }
}
#[cfg(test)]
mod tests;
