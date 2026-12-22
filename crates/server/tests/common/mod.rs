//! One new PostgreSQL database per test, on the server `TEST_DATABASE_URL` names. The
//! databases are left behind: use a disposable server, as `scripts/check.sh` does.
#![allow(dead_code)]

use agent_devbox_server::apps::AppStore;
use agent_devbox_server::store::Store;
use sqlx::{Connection, PgConnection};

#[derive(Clone)]
pub struct Db {
    pub store: Store,
    pub apps: AppStore,
    pub url: String,
}

async fn server() -> (String, PgConnection) {
    let url = std::env::var("TEST_DATABASE_URL").expect(
        "set TEST_DATABASE_URL to a disposable PostgreSQL server whose role may create databases, or run scripts/check.sh",
    );
    let conn = PgConnection::connect(&url)
        .await
        .expect("connect to TEST_DATABASE_URL");
    (url, conn)
}

/// A new database without any table.
pub async fn create(options: &str) -> String {
    let (server, mut conn) = server().await;
    let name = format!("adb_test_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE DATABASE {name} {options}"))
        .execute(&mut conn)
        .await
        .expect("create a test database");
    let mut url = url::Url::parse(&server).expect("TEST_DATABASE_URL is a URL");
    url.set_path(&name);
    url.into()
}

pub async fn open(url: &str) -> Db {
    let store = Store::connect_and_migrate(url).await.expect("migrations");
    Db {
        apps: AppStore::from_pool(store.pool().clone()),
        store,
        url: url.to_string(),
    }
}

pub async fn db() -> Db {
    open(&create("").await).await
}

impl Db {
    /// A copy as it is now: what restoring a backup taken now into a new database gives.
    pub async fn copy(&self) -> Db {
        let url = url::Url::parse(&self.url).unwrap();
        let name = url.path().trim_start_matches('/');
        // PostgreSQL copies only a database nobody is connected to; the pool reconnects.
        let (_, mut conn) = server().await;
        sqlx::query("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1")
            .bind(name)
            .execute(&mut conn)
            .await
            .unwrap();
        open(&create(&format!("TEMPLATE {name}")).await).await
    }

    pub async fn execute(&self, sql: &str) {
        sqlx::raw_sql(sql).execute(self.store.pool()).await.unwrap();
    }
}
