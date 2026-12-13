use super::*;
use crate::directory::catalog::{
    CatalogPage, CatalogQuery, CategoryPage, CATEGORY_PAGE_SIZE, SOFTWARE_PAGE_SIZE,
};

use crate::backend::db::{
    jsonb_text, lower, revision_or_zero,
    schema::{catalog_software as sw, catalog_software_state as state, stored_files as files},
    strpos, text_or,
};
use diesel::{
    dsl::{cardinality, exists, sql, IntoBoxed, LeftJoin},
    pg::Pg,
};
use diesel_async::AsyncPgConnection;

pub(super) type SoftwareQuery<'a> = IntoBoxed<'a, LeftJoin<sw::table, state::table>, Pg>;

pub(super) fn software_query<'a>() -> SoftwareQuery<'a> {
    sw::table.left_join(state::table).into_boxed()
}

fn matching(query: &CatalogQuery) -> SoftwareQuery<'_> {
    let mut rows = software_query();
    if !query.query.is_empty() {
        let names = sw::name.concat(" ").concat(sw::display_name);
        rows = rows.filter(strpos(lower(names), lower(&query.query)).gt(0));
    }
    if !query.category.is_empty() {
        let legacy = sw::categories
            .is_null()
            .or(cardinality(sw::categories).eq(0));
        rows = rows.filter(
            sw::categories
                .contains(vec![query.category.as_str()])
                .or(legacy.and(sw::category_tag.eq(&query.category))),
        );
    }
    rows
}

pub(super) async fn software_rows(
    conn: &mut AsyncPgConnection,
    rows: SoftwareQuery<'_>,
) -> diesel::QueryResult<Vec<SoftwareRow>> {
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
    // Bound each element and the number of non-null elements before transfer.
    // Diesel cannot use unnest() as a FROM source for these array subqueries.
    let categories = sql::<Array<Text>>(
        "ARRAY(SELECT left(v,128) FROM unnest(
        CASE WHEN cardinality(catalog_software.categories)>0 THEN catalog_software.categories
             ELSE ARRAY[catalog_software.category_tag] END
        ) v WHERE v IS NOT NULL LIMIT 32)",
    );
    let features = sql::<Array<Text>>(
        "ARRAY(SELECT left(v,300) FROM unnest(catalog_software.features) v WHERE v IS NOT NULL LIMIT 32)",
    );
    rows.select((
        exists(logo),
        exists(header),
        revision_or_zero(state::revision.nullable(), 0_i64),
        left_text(jsonb_text(state::logo_metadata.assume_not_null()), 16384).nullable(),
        left_text(jsonb_text(state::header_metadata.assume_not_null()), 16384).nullable(),
        sw::name,
        left_text(sw::display_name, 200),
        left_text(sw::family.assume_not_null(), 128).nullable(),
        state::development_status.nullable(),
        left_text(text_or(sw::description, ""), 4000),
        categories,
        features,
        left_text(sw::website_url.assume_not_null(), 2048).nullable(),
        left_text(sw::tech_stack.assume_not_null(), 1000).nullable(),
    ))
    .order((sw::display_order, lower(sw::display_name), sw::name))
    .load(conn)
    .await
}

impl From<CategoryRow> for Category {
    fn from(r: CategoryRow) -> Self {
        Self {
            name: r.name,
            label: r.label,
            emoji: r.emoji,
        }
    }
}
impl Database {
    pub async fn search_catalog(&self, query: &CatalogQuery) -> Result<CatalogPage, StoreError> {
        query.validate().map_err(|_| StoreError)?;
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        (&mut *conn)
            .build_transaction()
            .repeatable_read()
            .read_only()
            .run(async |conn| {
                let total = matching(query).count().get_result::<i64>(conn).await?;
                let page = matching(query)
                    .limit(SOFTWARE_PAGE_SIZE as i64)
                    .offset(i64::from(query.page) * SOFTWARE_PAGE_SIZE as i64);
                let software = software_rows(conn, page).await?;
                let kinds_total = kinds::table.count().get_result::<i64>(conn).await?;
                let categories = category_rows(
                    conn,
                    None,
                    CATEGORY_PAGE_SIZE as i64,
                    i64::from(query.kind_page) * CATEGORY_PAGE_SIZE as i64,
                )
                .await?
                .into_iter()
                .map(Category::from)
                .collect();
                let software: Vec<Software> = software.into_iter().map(Software::from).collect();
                let mut names: Vec<_> =
                    software.iter().flat_map(|s| s.categories.clone()).collect();
                names.push(query.category.clone());
                names.sort();
                names.dedup();
                let labels = category_rows(conn, Some(&names), names.len() as i64, 0)
                    .await?
                    .into_iter()
                    .map(Category::from)
                    .collect();
                Ok(CatalogPage {
                    preview: false,
                    software,
                    total,
                    page: query.page,
                    has_next: (i64::from(query.page) + 1) * (SOFTWARE_PAGE_SIZE as i64) < total,
                    kinds: CategoryPage {
                        categories,
                        total: kinds_total,
                        page: query.kind_page,
                        has_next: (i64::from(query.kind_page) + 1) * (CATEGORY_PAGE_SIZE as i64)
                            < kinds_total,
                    },
                    labels,
                })
            })
            .await
    }
}

#[cfg(test)]
mod tests;
