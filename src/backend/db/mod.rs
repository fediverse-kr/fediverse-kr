//! Diesel is an infrastructure detail: callers receive domain models, not rows,
//! SQL strings, connections, or Diesel expressions.
pub(crate) mod alerts;
pub(crate) mod api_login;
mod catalog_editing;
mod community;
mod directory;
pub(crate) mod dm_login;
#[cfg(test)]
pub(crate) mod fixtures;
mod hosting;
mod legacy;
mod media;
mod media_cleanup;
mod members;
mod moderation;
mod profile_refresh;
mod public_directory;
mod site_management;
mod site_registration;
mod transport;
mod worker_monitor;
pub(crate) use legacy::activation::activate_legacy;
pub(crate) use legacy::assets::preserve_legacy_assets;
pub(crate) use legacy::ensure_runtime_allowed;
pub(crate) use legacy::import_snapshot;
mod migrations;
mod schema;

use diesel::sql_types::{BigInt, Interval, Timestamptz};

#[diesel::declare_sql_function]
extern "SQL" {
    fn pg_advisory_xact_lock(key: BigInt);
    fn pg_try_advisory_xact_lock(key: BigInt) -> diesel::sql_types::Bool;
    // PostgreSQL SUM(bigint) widens to numeric. int8 rejects out-of-range totals.
    fn int8(
        total: diesel::sql_types::Nullable<diesel::sql_types::Numeric>,
    ) -> diesel::sql_types::Nullable<BigInt>;
    fn gen_random_uuid() -> diesel::sql_types::Uuid;
    fn date_bin(stride: Interval, source: Timestamptz, origin: Timestamptz) -> Timestamptz;
    fn strpos(
        value: diesel::sql_types::Text,
        needle: diesel::sql_types::Text,
    ) -> diesel::sql_types::Integer;
    #[sql_name = "coalesce"]
    fn revision_or_zero(value: diesel::sql_types::Nullable<BigInt>, fallback: BigInt) -> BigInt;
    fn char_length(value: diesel::sql_types::Text) -> diesel::sql_types::Integer;
    fn octet_length(value: diesel::sql_types::Text) -> diesel::sql_types::Integer;
    #[sql_name = "coalesce"]
    fn text_or(
        value: diesel::sql_types::Nullable<diesel::sql_types::Text>,
        fallback: diesel::sql_types::Text,
    ) -> diesel::sql_types::Text;
    #[sql_name = "text"]
    fn jsonb_text(value: diesel::sql_types::Jsonb) -> diesel::sql_types::Text;
    fn lower(value: diesel::sql_types::Text) -> diesel::sql_types::Text;
    fn clock_timestamp() -> Timestamptz;
    fn statement_timestamp() -> Timestamptz;
    #[sql_name = "greatest"]
    fn greatest_utc(
        a: diesel::sql_types::Timestamp,
        b: diesel::sql_types::Timestamp,
    ) -> diesel::sql_types::Timestamp;
    #[sql_name = "greatest"]
    fn greatest_instant(a: Timestamptz, b: Timestamptz) -> Timestamptz;
    #[sql_name = "left"]
    fn left_text(
        value: diesel::sql_types::Text,
        length: diesel::sql_types::Integer,
    ) -> diesel::sql_types::Text;
}

use diesel::result::ConnectionError;
use diesel_async::{
    pooled_connection::{bb8::Pool, AsyncDieselConnectionManager, ManagerConfig},
    AsyncPgConnection,
};
use std::time::Duration;

#[derive(Clone)]
pub struct Database {
    pub(crate) pool: Pool<AsyncPgConnection>,
}

/// Never includes SQL, remote messages, credentials or query parameters.
#[derive(Debug, Clone, Copy)]
pub struct StoreError;
impl From<diesel::result::Error> for StoreError {
    fn from(_: diesel::result::Error) -> Self {
        Self
    }
}
impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Database operation failed")
    }
}
impl std::error::Error for StoreError {}

pub(super) async fn connect(url: &str) -> Result<AsyncPgConnection, ConnectionError> {
    // diesel-async's default establish() uses NoTls. Supply an explicitly
    // validating TLS connector; remote connections cannot silently downgrade.
    let transport = transport::from_environment(url).map_err(|_| {
        ConnectionError::BadConnection("Database transport configuration failed".into())
    })?;
    let (client, connection) = transport
        .config
        .connect(tokio_postgres_rustls::MakeRustlsConnect::new(transport.tls))
        .await
        .map_err(|_| ConnectionError::BadConnection("Database connection failed".into()))?;
    let mut connection =
        AsyncPgConnection::try_from_client_and_connection(client, connection).await?;
    use diesel_async::SimpleAsyncConnection;
    connection.batch_execute("SET statement_timeout = '15s'; SET lock_timeout = '5s'; SET idle_in_transaction_session_timeout = '15s';").await
        .map_err(|_| ConnectionError::BadConnection("Database session setup failed".into()))?;
    Ok(connection)
}

// PostgreSQL table-level fence shared by mapping publishers, retirement and cutover.
// Background GC intentionally uses NOWAIT instead.
async fn lock_stored_files(conn: &mut AsyncPgConnection) -> diesel::QueryResult<()> {
    use diesel_async::RunQueryDsl;
    diesel::sql_query("LOCK TABLE stored_files IN SHARE ROW EXCLUSIVE MODE")
        .execute(conn)
        .await?;
    Ok(())
}

impl Database {
    pub async fn ping(&self) -> Result<(), StoreError> {
        use diesel_async::RunQueryDsl;
        let mut conn = self.pool.get().await.map_err(|_| StoreError)?;
        use diesel::expression::IntoSql;
        diesel::select(1.into_sql::<diesel::sql_types::Integer>())
            .get_result::<i32>(&mut conn)
            .await?;
        Ok(())
    }
    pub async fn connect(url: &str) -> Result<Self, StoreError> {
        let mut config = ManagerConfig::default();
        config.custom_setup = Box::new(|url| Box::pin(connect(url)));
        let manager = AsyncDieselConnectionManager::new_with_config(url, config);
        let pool = Pool::builder()
            .max_size(8)
            .connection_timeout(Duration::from_secs(5))
            .build(manager)
            .await
            .map_err(|_| StoreError)?;
        Ok(Self { pool })
    }
    pub async fn migrate(url: &str) -> Result<(), StoreError> {
        migrations::run(url).await
    }
}
