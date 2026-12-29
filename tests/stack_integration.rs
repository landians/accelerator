use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use accelerator::builder::LevelCacheBuilder;
use accelerator::cache::ReadOptions;
use accelerator::config::CacheMode;
use accelerator::loader::{Loader, MLoader};
use accelerator::{CacheError, CacheResult, local, remote};
use redis::AsyncCommands;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct DbUser {
    id: u64,
    name: String,
}

#[derive(Clone)]
struct PgUserLoader {
    pool: PgPool,
    load_calls: Arc<AtomicUsize>,
    mload_calls: Arc<AtomicUsize>,
}

impl PgUserLoader {
    fn new(pool: PgPool) -> Self {
        Self {
            pool,
            load_calls: Arc::new(AtomicUsize::new(0)),
            mload_calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn load_calls(&self) -> usize {
        self.load_calls.load(Ordering::SeqCst)
    }

    fn mload_calls(&self) -> usize {
        self.mload_calls.load(Ordering::SeqCst)
    }
}

impl Loader<u64, DbUser> for PgUserLoader {
    async fn load(&self, key: &u64) -> CacheResult<Option<DbUser>> {
        self.load_calls.fetch_add(1, Ordering::SeqCst);

        let row = sqlx::query_as::<_, (i64, String)>(
            "SELECT id, name FROM accelerator_users WHERE id = $1",
        )
        .bind((*key).cast_signed())
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| CacheError::Loader(format!("sqlx load failed: {err}")))?;

        Ok(row.map(|(id, name)| DbUser {
            id: id.cast_unsigned(),
            name,
        }))
    }
}

impl MLoader<u64, DbUser> for PgUserLoader {
    async fn mload(&self, keys: &[u64]) -> CacheResult<HashMap<u64, Option<DbUser>>> {
        self.mload_calls.fetch_add(1, Ordering::SeqCst);

        if keys.is_empty() {
            return Ok(HashMap::new());
        }

        let ids = keys
            .iter()
            .map(|key| (*key).cast_signed())
            .collect::<Vec<_>>();
        let rows = sqlx::query_as::<_, (i64, String)>(
            "SELECT id, name FROM accelerator_users WHERE id = ANY($1::bigint[])",
        )
        .bind(&ids)
        .fetch_all(&self.pool)
        .await
        .map_err(|err| CacheError::Loader(format!("sqlx mload failed: {err}")))?;

        let mut found = HashMap::with_capacity(rows.len());
        for (id, name) in rows {
            found.insert(
                id.cast_unsigned(),
                DbUser {
                    id: id.cast_unsigned(),
                    name,
                },
            );
        }

        let mut values = HashMap::with_capacity(keys.len());
        for key in keys {
            values.insert(*key, found.get(key).cloned());
        }

        Ok(values)
    }
}

fn redis_url() -> String {
    std::env::var("ACCELERATOR_TEST_REDIS_URL")
        .unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string())
}

fn postgres_dsn() -> String {
    std::env::var("ACCELERATOR_TEST_POSTGRES_DSN").unwrap_or_else(|_| {
        "postgres://accelerator:accelerator@127.0.0.1:5432/accelerator".to_string()
    })
}

async fn redis_ready(url: &str) -> bool {
    let Ok(client) = redis::Client::open(url) else {
        return false;
    };

    let Ok(mut conn) = client.get_multiplexed_async_connection().await else {
        return false;
    };

    conn.ping::<String>().await.is_ok()
}

async fn postgres_connect(dsn: &str) -> Option<PgPool> {
    PgPoolOptions::new()
        .max_connections(5)
        .acquire_timeout(Duration::from_secs(2))
        .connect(dsn)
        .await
        .ok()
}

fn unique_scope(tag: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{tag}-{}-{nanos}", std::process::id())
}

async fn skip_if_stack_unavailable(test_name: &str) -> Option<(String, PgPool)> {
    let redis = redis_url();
    if !redis_ready(&redis).await {
        eprintln!("skip `{test_name}`: redis is not reachable at {redis}");
        return None;
    }

    let dsn = postgres_dsn();
    let Some(pg_client) = postgres_connect(&dsn).await else {
        eprintln!("skip `{test_name}`: postgres is not reachable with dsn `{dsn}`");
        return None;
    };

    Some((redis, pg_client))
}

async fn seed_stack_users(pg_pool: &PgPool, user_1: i64, user_2: i64) {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS accelerator_users (id BIGINT PRIMARY KEY, name TEXT NOT NULL)",
    )
    .execute(pg_pool)
    .await
    .unwrap();

    for (id, name) in [(user_1, "alice-v1"), (user_2, "bob-v1")] {
        sqlx::query(
            "INSERT INTO accelerator_users(id, name) VALUES($1, $2)
             ON CONFLICT(id) DO UPDATE SET name = EXCLUDED.name",
        )
        .bind(id)
        .bind(name)
        .execute(pg_pool)
        .await
        .unwrap();
    }
}

fn build_stack_cache(
    redis: String,
    area: String,
    scope: String,
    loader: PgUserLoader,
) -> accelerator::LevelCache<u64, DbUser, PgUserLoader> {
    let local_backend = local::moka::<DbUser>().max_capacity(128).build().unwrap();
    let remote_backend = remote::redis::<DbUser>()
        .url(redis)
        .key_prefix(scope)
        .build()
        .unwrap();

    LevelCacheBuilder::<u64, DbUser, PgUserLoader>::new()
        .area(area)
        .mode(CacheMode::Both)
        .local(local_backend)
        .remote(remote_backend)
        .penetration_protect(false)
        .loader(loader)
        .local_ttl(Duration::from_secs(60))
        .remote_ttl(Duration::from_secs(120))
        .null_ttl(Duration::from_secs(10))
        .build()
        .unwrap()
}

#[tokio::test]
async fn cache_component_works_with_redis_and_postgres_loader() {
    let Some((redis, pg_pool)) =
        skip_if_stack_unavailable("cache_component_works_with_redis_and_postgres_loader").await
    else {
        return;
    };

    let (user_1, user_2) = (91_001_i64, 91_002_i64);
    let (uid_1, uid_2) = (user_1.cast_unsigned(), user_2.cast_unsigned());
    seed_stack_users(&pg_pool, user_1, user_2).await;

    let scope = unique_scope("stack-it");
    let area = format!("area-{scope}");
    let loader = PgUserLoader::new(pg_pool.clone());
    let loader_probe = loader.clone();
    let cache = build_stack_cache(redis, area.clone(), scope, loader);

    let expected_alice = Some(DbUser {
        id: uid_1,
        name: "alice-v1".to_string(),
    });
    let opts = ReadOptions::default();
    assert_eq!(cache.get(&uid_1, &opts).await.unwrap(), expected_alice);
    assert_eq!(loader_probe.load_calls(), 1);

    sqlx::query("UPDATE accelerator_users SET name = $2 WHERE id = $1")
        .bind(user_1)
        .bind("alice-v2")
        .execute(&pg_pool)
        .await
        .unwrap();

    assert_eq!(cache.get(&uid_1, &opts).await.unwrap(), expected_alice);
    assert_eq!(loader_probe.load_calls(), 1);

    let batch = cache
        .mget(&[uid_1, uid_2, 91_003_u64], &opts)
        .await
        .unwrap();
    assert_eq!(batch.get(&uid_1).cloned().flatten(), expected_alice);
    assert_eq!(
        batch.get(&uid_2).cloned().flatten(),
        Some(DbUser {
            id: uid_2,
            name: "bob-v1".to_string()
        })
    );
    assert_eq!(batch.get(&91_003_u64).cloned().flatten(), None);
    assert_eq!(loader_probe.mload_calls(), 1);

    let otel = cache.otel_metric_points();
    assert_eq!(otel.len(), 16);
    assert!(
        otel.iter()
            .all(|p| p.attributes == vec![("area", area.clone())])
    );

    cache.del(&uid_1).await.unwrap();
    let no_load = ReadOptions {
        allow_stale: false,
        disable_load: true,
    };
    assert_eq!(cache.get(&uid_1, &no_load).await.unwrap(), None);

    sqlx::query("DELETE FROM accelerator_users WHERE id = ANY($1::bigint[])")
        .bind(vec![user_1, user_2])
        .execute(&pg_pool)
        .await
        .unwrap();
}
