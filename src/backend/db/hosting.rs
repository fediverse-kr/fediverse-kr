use super::{
    lower,
    members::authorize_action,
    schema::{hosting_service_edits as edits, hosting_services as services},
    Database,
};
use crate::hosting::OperatorRegion;
use crate::{
    backend::{
        auth::AuthenticatedSession,
        hosting::{self as domain, Error},
    },
    hosting::{HostingEdit, HostingHistory, HostingPage, HostingRevision, HostingService},
};
use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use diesel::{
    dsl::{case_when, count_star, now, row_number},
    pg::expression::extensions::IntervalDsl,
    prelude::*,
    sql_types::{BigInt, Integer, Text, Timestamptz},
};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};

#[cfg(test)]
mod tests;
impl From<diesel::result::Error> for Error {
    fn from(_: diesel::result::Error) -> Self {
        Self::Unavailable
    }
}

#[diesel::declare_sql_function]
extern "SQL" {
    fn md5(value: Text) -> Text;
    #[sql_name = "mod"]
    fn remainder(value: BigInt, modulus: BigInt) -> BigInt;
}

#[derive(Queryable, Selectable, Insertable, AsChangeset)]
#[diesel(table_name=services, treat_none_as_null=true)]
struct Fields {
    name: String,
    website_url: String,
    scope: String,
    software: String,
    provider_responsibilities: String,
    customer_responsibilities: String,
    source_url: String,
    checked_on: Option<NaiveDate>,
    operator_region: String,
    korean_support: Option<bool>,
    classification_source_url: String,
}
impl TryFrom<HostingEdit> for Fields {
    type Error = Error;
    fn try_from(edit: HostingEdit) -> Result<Self, Error> {
        Ok(Self {
            name: edit.name,
            website_url: edit.website_url,
            scope: edit.scope,
            software: edit.software,
            provider_responsibilities: edit.provider_responsibilities,
            customer_responsibilities: edit.customer_responsibilities,
            source_url: edit.source_url,
            checked_on: (!edit.checked_on.is_empty())
                .then(|| NaiveDate::parse_from_str(&edit.checked_on, "%Y-%m-%d"))
                .transpose()
                .map_err(|_| Error::Invalid)?,
            operator_region: edit.operator_region.as_str().to_owned(),
            korean_support: edit.korean_support,
            classification_source_url: edit.classification_source_url,
        })
    }
}
#[derive(Queryable, Selectable)]
#[diesel(table_name=services)]
struct Row {
    slug: String,
    revision: i64,
    #[diesel(embed)]
    edit: Fields,
}
impl Row {
    fn dto(self) -> Result<HostingService, Error> {
        Ok(HostingService {
            slug: self.slug,
            revision: self.revision,
            edit: HostingEdit {
                name: self.edit.name,
                website_url: self.edit.website_url,
                scope: self.edit.scope,
                software: self.edit.software,
                provider_responsibilities: self.edit.provider_responsibilities,
                customer_responsibilities: self.edit.customer_responsibilities,
                source_url: self.edit.source_url,
                checked_on: self
                    .edit
                    .checked_on
                    .map(|date| date.to_string())
                    .unwrap_or_default(),
                operator_region: match self.edit.operator_region.as_str() {
                    "korea" => OperatorRegion::Korea,
                    "overseas" => OperatorRegion::Overseas,
                    "unknown" => OperatorRegion::Unknown,
                    _ => return Err(Error::Unavailable),
                },
                korean_support: self.edit.korean_support,
                classification_source_url: self.edit.classification_source_url,
            },
        })
    }
}
async fn load(conn: &mut AsyncPgConnection, slug: &str) -> Result<HostingService, Error> {
    services::table
        .find(slug)
        .select(Row::as_select())
        .first(conn)
        .await
        .optional()?
        .ok_or(Error::Missing)?
        .dto()
}
async fn writable(
    conn: &mut AsyncPgConnection,
    session: &AuthenticatedSession,
) -> Result<(), Error> {
    authorize_action(conn, session, true).await?;
    let n = edits::table
        .filter(edits::actor_id.eq(session.member.id))
        .filter(edits::created_at.gt(now.into_sql::<Timestamptz>() - 1.minute()))
        .count()
        .get_result::<i64>(conn)
        .await?;
    if n >= 30 {
        return Err(Error::RateLimited);
    }
    Ok(())
}
async fn record(
    conn: &mut AsyncPgConnection,
    session: &AuthenticatedSession,
    service: &HostingService,
    action: &str,
    summary: &str,
) -> Result<(), Error> {
    let snapshot = serde_json::to_value(&service.edit).map_err(|_| Error::Unavailable)?;
    diesel::insert_into(edits::table)
        .values((
            edits::slug.eq(&service.slug),
            edits::revision.eq(service.revision),
            edits::actor_id.eq(session.member.id),
            edits::action.eq(action),
            edits::summary.eq(summary),
            edits::snapshot.eq(snapshot),
        ))
        .execute(conn)
        .await?;
    Ok(())
}
async fn save_locked(
    conn: &mut AsyncPgConnection,
    session: &AuthenticatedSession,
    slug: &str,
    revision: i64,
    edit: HostingEdit,
    summary: &str,
    action: &str,
) -> Result<HostingService, Error> {
    // Member/session locks precede this row lock. Serialize concurrent writers before CAS.
    let before = services::table
        .find(slug)
        .select(Row::as_select())
        .for_update()
        .first(conn)
        .await
        .optional()?
        .ok_or(Error::Missing)?
        .dto()?;
    if before.revision != revision {
        return Err(Error::Conflict);
    }
    if before.edit == edit {
        return Ok(before);
    }
    let after = diesel::update(services::table.find(slug))
        .set((
            Fields::try_from(edit)?,
            services::revision.eq(services::revision + 1),
            services::updated_at.eq(now),
        ))
        .returning(Row::as_returning())
        .get_result(conn)
        .await?
        .dto()?;
    record(conn, session, &after, action, summary).await?;
    Ok(after)
}
impl Database {
    pub async fn hosting_list(&self, page: u32, rotation_day: u32) -> Result<HostingPage, Error> {
        if page > 10000 {
            return Err(Error::Invalid);
        }
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        // Rotate a stable slug-hash ring, independently in each region. Names and
        // registration timestamps confer no permanent position. Windowing happens
        // BEFORE LIMIT/OFFSET; the caller pins rotation_day across pagination.
        let region = services::operator_region;
        let priority = case_when(region.eq("korea"), 0.into_sql::<Integer>())
            .when(region.eq("overseas"), 1)
            .otherwise(2);
        let peers = || count_star().partition_by(region);
        let rank = row_number()
            .partition_by(region)
            .window_order((md5(services::slug), services::slug));
        let shift = remainder(i64::from(rotation_day), peers());
        // Start with the offset: Diesel implements numeric operators on binds, not windows.
        let offset = (-1_i64).into_sql::<BigInt>() + rank + peers() - shift;
        let position = remainder(offset, peers());
        let mut rows = services::table
            .order((priority, position))
            .limit(21)
            .offset(i64::from(page) * 20)
            .select(Row::as_select())
            .load(&mut conn)
            .await?;
        let has_next = rows.len() > 20;
        rows.truncate(20);
        Ok(HostingPage {
            items: rows.into_iter().map(Row::dto).collect::<Result<_, _>>()?,
            page,
            rotation_day,
            has_next,
        })
    }
    pub async fn hosting(&self, slug: &str) -> Result<HostingService, Error> {
        domain::slug(slug)?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        load(&mut conn, slug).await
    }
    pub async fn create_hosting(
        &self,
        session: &AuthenticatedSession,
        slug: &str,
        edit: HostingEdit,
        summary: String,
    ) -> Result<HostingService, Error> {
        let slug = domain::slug(slug)?;
        let (edit, summary) = domain::validate(edit, summary)?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                writable(conn, session).await?;
                // Serialize registration across slug and website checks.
                diesel::select(super::pg_advisory_xact_lock(6810476213310_i64))
                    .execute(conn)
                    .await?;
                let exists = diesel::select(diesel::dsl::exists(
                    services::table.filter(
                        services::slug
                            .eq(&slug)
                            .or(lower(services::website_url).eq(lower(&edit.website_url))),
                    ),
                ))
                .get_result::<bool>(conn)
                .await?;
                if exists {
                    return Err(Error::Duplicate);
                }
                let saved = diesel::insert_into(services::table)
                    .values((services::slug.eq(&slug), Fields::try_from(edit)?))
                    .returning(Row::as_returning())
                    .get_result(conn)
                    .await?
                    .dto()?;
                record(conn, session, &saved, "create", &summary).await?;
                Ok(saved)
            })
            .await
    }
    pub async fn save_hosting(
        &self,
        session: &AuthenticatedSession,
        slug: &str,
        revision: i64,
        edit: HostingEdit,
        summary: String,
    ) -> Result<HostingService, Error> {
        domain::slug(slug)?;
        if revision < 1 {
            return Err(Error::Invalid);
        }
        let (edit, summary) = domain::validate(edit, summary)?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                writable(conn, session).await?;
                save_locked(conn, session, slug, revision, edit, &summary, "edit").await
            })
            .await
    }
    pub async fn hosting_revision(&self, slug: &str, revision: i64) -> Result<HostingEdit, Error> {
        domain::slug(slug)?;
        if revision < 1 {
            return Err(Error::Invalid);
        }
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        let value = edits::table
            .find((slug, revision))
            .select(edits::snapshot)
            .first::<serde_json::Value>(&mut conn)
            .await
            .optional()?
            .ok_or(Error::Missing)?;
        serde_json::from_value(value).map_err(|_| Error::Unavailable)
    }
    pub async fn restore_hosting(
        &self,
        session: &AuthenticatedSession,
        slug: &str,
        current: i64,
        previous: i64,
        summary: String,
    ) -> Result<HostingService, Error> {
        domain::slug(slug)?;
        if current < 1 || previous < 1 || current == previous {
            return Err(Error::Invalid);
        }
        let edit = self.hosting_revision(slug, previous).await?;
        let (edit, summary) = domain::validate(edit, summary)?;
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                writable(conn, session).await?;
                save_locked(conn, session, slug, current, edit, &summary, "restore").await
            })
            .await
    }
    pub async fn hosting_history(&self, slug: &str, page: u32) -> Result<HostingHistory, Error> {
        domain::slug(slug)?;
        if page > 10000 {
            return Err(Error::Invalid);
        }
        #[derive(Queryable)]
        struct Item {
            revision: i64,
            action: String,
            summary: String,
            created_at: DateTime<Utc>,
        }
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        services::table
            .find(slug)
            .select(services::revision)
            .first::<i64>(&mut conn)
            .await
            .optional()?
            .ok_or(Error::Missing)?;
        let mut rows = edits::table
            .filter(edits::slug.eq(slug))
            .order(edits::revision.desc())
            .limit(21)
            .offset(i64::from(page) * 20)
            .select((
                edits::revision,
                edits::action,
                edits::summary,
                edits::created_at,
            ))
            .load::<Item>(&mut conn)
            .await?;
        let has_next = rows.len() > 20;
        rows.truncate(20);
        Ok(HostingHistory {
            entries: rows
                .into_iter()
                .map(|r| HostingRevision {
                    revision: r.revision,
                    action: r.action,
                    summary: r.summary,
                    created_at: r.created_at.to_rfc3339_opts(SecondsFormat::Secs, true),
                })
                .collect(),
            page,
            has_next,
        })
    }
}
