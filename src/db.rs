use std::sync::OnceLock;

use anyhow::{Context, Result};
use diesel::prelude::*;
use diesel_async::{
    AsyncPgConnection, RunQueryDsl,
    async_connection_wrapper::AsyncConnectionWrapper,
    pooled_connection::{
        AsyncDieselConnectionManager, ManagerConfig,
        deadpool::{Hook, Pool},
    },
};
use diesel_migrations::{EmbeddedMigrations, MigrationHarness, embed_migrations};
use futures_util::FutureExt as _;
use std::time::Duration;

use crate::schema::users;

const MIGRATIONS: EmbeddedMigrations = embed_migrations!("migrations");

pub type DbPool = Pool<AsyncPgConnection>;

/// An enum stored as TEXT, with diesel, serde and Display impls. Unknown text is an error, not a
/// default.
macro_rules! text_enum {
    ($(#[$meta:meta])* $vis:vis enum $name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, diesel::expression::AsExpression, diesel::deserialize::FromSqlRow)]
        #[diesel(sql_type = diesel::sql_types::Text)]
        $vis enum $name {
            $($variant),+
        }

        impl $name {
            pub const ALL: &[Self] = &[$(Self::$variant),+];

            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text),+
                }
            }

            pub fn parse(s: &str) -> Option<Self> {
                Self::ALL.iter().copied().find(|v| v.as_str() == s)
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl diesel::serialize::ToSql<diesel::sql_types::Text, diesel::pg::Pg> for $name {
            fn to_sql<'b>(
                &'b self,
                out: &mut diesel::serialize::Output<'b, '_, diesel::pg::Pg>,
            ) -> diesel::serialize::Result {
                <str as diesel::serialize::ToSql<diesel::sql_types::Text, diesel::pg::Pg>>::to_sql(
                    self.as_str(),
                    out,
                )
            }
        }

        impl diesel::deserialize::FromSql<diesel::sql_types::Text, diesel::pg::Pg> for $name {
            fn from_sql(bytes: diesel::pg::PgValue<'_>) -> diesel::deserialize::Result<Self> {
                let s = <String as diesel::deserialize::FromSql<
                    diesel::sql_types::Text,
                    diesel::pg::Pg,
                >>::from_sql(bytes)?;
                Self::parse(&s)
                    .ok_or_else(|| format!("unknown {} {s:?}", stringify!($name)).into())
            }
        }

        // Case-insensitive: GitHub's REST API sends "open", GraphQL "OPEN".
        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let s = <String as serde::Deserialize>::deserialize(d)?;
                Self::ALL
                    .iter()
                    .copied()
                    .find(|v| v.as_str().eq_ignore_ascii_case(&s))
                    .ok_or_else(|| {
                        serde::de::Error::custom(format!("unknown {} {s:?}", stringify!($name)))
                    })
            }
        }
    };
}
pub(crate) use text_enum;

text_enum! {
    /// Ordered by what the role may do.
    #[derive(PartialOrd, Ord)]
    pub enum Role {
        Reader => "reader",
        Editor => "editor",
        Admin => "admin",
    }
}

/// Anyone with access, whatever their role; stored in the `users` table.
#[derive(Clone, Debug, Queryable, Selectable)]
#[diesel(table_name = users)]
pub struct User {
    pub id: i32,
    pub github_login: String,
    pub role: Role,
}

impl User {
    pub fn can_edit(&self) -> bool {
        self.role >= Role::Editor
    }

    pub fn is_admin(&self) -> bool {
        self.role == Role::Admin
    }
}

// Neon requires TLS, diesel-async connects in plaintext by default.
fn tls() -> tokio_postgres_rustls::MakeRustlsConnect {
    static TLS: OnceLock<tokio_postgres_rustls::MakeRustlsConnect> = OnceLock::new();
    #[allow(
        clippy::expect_used,
        reason = "fails only if the crypto provider lacks TLS 1.2/1.3"
    )]
    TLS.get_or_init(|| {
        let roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        let config = rustls::ClientConfig::builder_with_provider(
            rustls::crypto::aws_lc_rs::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .expect("aws-lc-rs supports the default protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
        tokio_postgres_rustls::MakeRustlsConnect::new(config)
    })
    .clone()
}

async fn connect(url: &str) -> Result<AsyncPgConnection, ConnectionError> {
    // Attempts, failed ones too: even those can wake Neon.
    crate::metrics::db_connect();
    let bad = |e: String| ConnectionError::BadConnection(e);
    let mut config: tokio_postgres::Config = url.parse().map_err(|e| bad(format!("{e}")))?;
    // Neon cold starts take a few seconds; anything far beyond that is an outage.
    config.connect_timeout(Duration::from_secs(20));
    let (client, connection) = config
        .connect(tls())
        .await
        .map_err(|e| bad(e.to_string()))?;
    AsyncPgConnection::try_from_client_and_connection(client, connection).await
}

pub async fn init(url: &str) -> Result<DbPool> {
    migrate(url).await?;
    pool(url).await
}

async fn migrate(url: &str) -> Result<()> {
    let conn = connect(url).await.context("connecting for migrations")?;
    // diesel_migrations is sync-only.
    let mut wrapper = AsyncConnectionWrapper::<AsyncPgConnection>::from(conn);
    tokio::task::spawn_blocking(move || {
        wrapper
            .run_pending_migrations(MIGRATIONS)
            .map(|_| ())
            .map_err(|e| anyhow::anyhow!("migration failed: {e}"))
    })
    .await??;
    Ok(())
}

pub async fn pool(url: &str) -> Result<DbPool> {
    let mut manager_config = ManagerConfig::default();
    manager_config.custom_setup = Box::new(|url| connect(url).boxed());
    let manager =
        AsyncDieselConnectionManager::<AsyncPgConnection>::new_with_config(url, manager_config);
    // Without timeouts a slow or unreachable Neon hangs requests instead of failing them.
    let pool = Pool::builder(manager)
        // A checkout ends in one successful ping or one new connection: what keeps Neon awake.
        .post_create(Hook::sync_fn(|_, _| {
            crate::metrics::db_checkout();
            Ok(())
        }))
        .post_recycle(Hook::sync_fn(|_, _| {
            crate::metrics::db_checkout();
            Ok(())
        }))
        .max_size(8)
        .wait_timeout(Some(Duration::from_secs(30)))
        .create_timeout(Some(Duration::from_secs(30)))
        .recycle_timeout(Some(Duration::from_secs(10)))
        .runtime(deadpool::Runtime::Tokio1)
        .build()?;

    // Fail at startup, not on the first request.
    let mut conn = pool.get().await?;
    diesel::sql_query("SELECT 1").execute(&mut conn).await?;
    Ok(pool)
}

/// Seeds EDITOR_WHITELIST into an empty DB only, so a handle that gets renamed or freed later
/// can't be claimed by whoever registers it next.
pub async fn seed_users(pool: &DbPool, handles: &[String]) -> Result<()> {
    let mut conn = pool.get().await?;
    let existing: i64 = users::table.count().get_result(&mut conn).await?;
    if existing > 0 {
        return Ok(());
    }
    let rows: Vec<_> = handles.iter().map(|h| users::github_login.eq(h)).collect();
    diesel::insert_into(users::table)
        .values(&rows)
        .on_conflict_do_nothing()
        .execute(&mut conn)
        .await?;
    Ok(())
}

/// What the session cookie says: who, and since when.
pub struct Session {
    pub user_id: i32,
    pub issued: chrono::DateTime<chrono::Utc>,
}

/// The session's user, None if deactivated or signed out since the cookie was issued.
pub async fn session_user(conn: &mut AsyncPgConnection, s: &Session) -> Result<Option<User>> {
    Ok(users::table
        .find(s.user_id)
        .filter(users::deactivated_at.is_null())
        .filter(
            users::signed_out_at
                .is_null()
                .or(users::signed_out_at.lt(s.issued)),
        )
        .select(User::as_select())
        .first(conn)
        .await
        .optional()?)
}

/// Voids all of the user's sessions issued until now.
pub async fn sign_out(conn: &mut AsyncPgConnection, user_id: i32) -> Result<()> {
    diesel::update(users::table.find(user_id))
        .set(users::signed_out_at.eq(diesel::dsl::now))
        .execute(conn)
        .await?;
    Ok(())
}

/// The dev login's user, None if missing or deactivated. Only creates it (as admin) in an empty
/// DB, so a dev server pointed at a real DB can't leave an admin row for whoever owns the handle.
pub async fn dev_user(pool: &DbPool, login: &str) -> Result<Option<User>> {
    let mut conn = pool.get().await?;
    let existing: i64 = users::table.count().get_result(&mut conn).await?;
    if existing == 0 {
        diesel::insert_into(users::table)
            .values((users::github_login.eq(login), users::role.eq(Role::Admin)))
            .execute(&mut conn)
            .await?;
    }
    Ok(users::table
        .filter(users::github_login.eq(login))
        .filter(users::deactivated_at.is_null())
        .select(User::as_select())
        .first(&mut conn)
        .await
        .optional()?)
}

/// Matches by GitHub id first; falls back to the whitelisted handle and binds the id to it.
/// Deactivated users don't match, so they can't sign in.
pub async fn user_for_github_user(
    pool: &DbPool,
    github_id: i64,
    login: &str,
) -> Result<Option<User>> {
    let mut conn = pool.get().await?;
    let login = login.to_lowercase();

    if let Some(user) = users::table
        .filter(users::github_id.eq(github_id))
        .filter(users::deactivated_at.is_null())
        .select(User::as_select())
        .first(&mut conn)
        .await
        .optional()?
    {
        if user.github_login == login {
            return Ok(Some(user));
        }
        // Follow a GitHub rename, unless another row (e.g. a deactivated one) holds that name.
        let renamed = diesel::update(users::table.find(user.id))
            .set(users::github_login.eq(&login))
            .execute(&mut conn)
            .await;
        return match renamed {
            Ok(_) => Ok(Some(User {
                github_login: login,
                ..user
            })),
            Err(diesel::result::Error::DatabaseError(
                diesel::result::DatabaseErrorKind::UniqueViolation,
                _,
            )) => {
                tracing::warn!(old = %user.github_login, new = %login, "rename skipped: login taken");
                Ok(Some(user))
            }
            Err(e) => Err(e.into()),
        };
    }

    Ok(diesel::update(
        users::table
            .filter(users::github_login.eq(&login))
            .filter(users::github_id.is_null())
            .filter(users::deactivated_at.is_null()),
    )
    .set(users::github_id.eq(github_id))
    .returning(User::as_returning())
    .get_result(&mut conn)
    .await
    .optional()?)
}

#[derive(Debug, Queryable, Selectable)]
#[diesel(table_name = users)]
pub struct UserRow {
    pub id: i32,
    pub github_login: String,
    pub github_id: Option<i64>,
    pub role: Role,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub deactivated_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Active users first, then deactivated ones with who deactivated them.
pub async fn list_users(pool: &DbPool) -> Result<Vec<(UserRow, Option<String>)>> {
    let mut conn = pool.get().await?;
    let by = diesel::alias!(users as by);
    Ok(users::table
        .left_join(by.on(users::deactivated_by.eq(by.field(users::id).nullable())))
        .order((users::deactivated_at.is_not_null(), users::github_login))
        .select((
            UserRow::as_select(),
            by.field(users::github_login).nullable(),
        ))
        .load(&mut conn)
        .await?)
}

/// The existing user holding this handle or GitHub account, if any.
pub async fn find_user(pool: &DbPool, login: &str, github_id: i64) -> Result<Option<String>> {
    let mut conn = pool.get().await?;
    Ok(users::table
        .filter(
            users::github_login
                .eq(login)
                .or(users::github_id.eq(github_id)),
        )
        .select(users::github_login)
        .first(&mut conn)
        .await
        .optional()?)
}

pub async fn add_user(pool: &DbPool, login: &str, github_id: i64, role: Role) -> Result<()> {
    let mut conn = pool.get().await?;
    diesel::insert_into(users::table)
        .values((
            users::github_login.eq(login),
            users::github_id.eq(github_id),
            users::role.eq(role),
        ))
        .execute(&mut conn)
        .await?;
    Ok(())
}

pub async fn set_role(pool: &DbPool, id: i32, role: Role) -> Result<Option<String>> {
    let mut conn = pool.get().await?;
    Ok(diesel::update(
        users::table
            .find(id)
            .filter(users::deactivated_at.is_null()),
    )
    .set(users::role.eq(role))
    .returning(users::github_login)
    .get_result(&mut conn)
    .await
    .optional()?)
}

/// Soft delete: the row, its votes and history stay; sign-in and sessions stop working.
pub async fn deactivate(pool: &DbPool, id: i32, by: i32) -> Result<Option<String>> {
    let mut conn = pool.get().await?;
    Ok(diesel::update(
        users::table
            .find(id)
            .filter(users::deactivated_at.is_null()),
    )
    .set((
        users::deactivated_at.eq(diesel::dsl::now),
        users::deactivated_by.eq(by),
    ))
    .returning(users::github_login)
    .get_result(&mut conn)
    .await
    .optional()?)
}

/// The test database's URL once it's migrated; None unless TWIX_TEST_DATABASE_URL is set.
#[cfg(test)]
pub async fn test_database_url() -> Option<String> {
    static MIGRATED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    let url = std::env::var("TWIX_TEST_DATABASE_URL").ok()?;
    // Tests run in parallel; migrating twice at once would race.
    MIGRATED
        .get_or_init(|| async { migrate(&url).await.expect("migrations") })
        .await;
    Some(url)
}

/// A pool that never connects, for tests that must be refused before reaching the database.
#[cfg(test)]
pub fn unconnected_pool() -> DbPool {
    unconnected_pool_counting(Default::default())
}

/// Like [`unconnected_pool`], counting connection attempts in `tries`.
#[cfg(test)]
pub fn unconnected_pool_counting(tries: std::sync::Arc<std::sync::atomic::AtomicUsize>) -> DbPool {
    let mut config = ManagerConfig::default();
    config.custom_setup = Box::new(move |_| {
        tries.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::future::ready(Err(ConnectionError::BadConnection("unconnected".into()))).boxed()
    });
    let manager = AsyncDieselConnectionManager::<AsyncPgConnection>::new_with_config(
        "postgres://127.0.0.1:1/none",
        config,
    );
    Pool::builder(manager)
        .wait_timeout(Some(Duration::from_millis(200)))
        .create_timeout(Some(Duration::from_millis(200)))
        .runtime(deadpool::Runtime::Tokio1)
        .build()
        .expect("pool")
}

#[cfg(test)]
mod tests {
    use super::Role;

    #[test]
    fn roles_order_and_round_trip() {
        assert!(Role::Reader < Role::Editor && Role::Editor < Role::Admin);
        for &r in Role::ALL {
            assert_eq!(Role::parse(r.as_str()), Some(r));
        }
        assert_eq!(Role::parse("root"), None);
        let admin: Role = serde_json::from_str("\"admin\"").unwrap();
        assert_eq!(admin, Role::Admin);
        assert!(serde_json::from_str::<Role>("\"root\"").is_err());
    }
}
