//! Through a real PgBouncer in transaction-pooling mode (`TEST_PGBOUNCER=1 scripts/test.sh`, which sets
//! DATABASE_URL_TEST to PgBouncer and DATABASE_URL_TEST_DIRECT to PostgreSQL; skipped otherwise). The whole test
//! suite also runs that way; this file holds what is specific to PgBouncer.

mod common;

use fiscenvo_asp::config::Cluster;

/// sqlx prepares a statement (Parse, Describe, Sync) and runs it (Bind, Execute, Sync) in two round trips. Between
/// them PgBouncer may give the server connection to another client: an unnamed statement then meets another
/// client's Bind ("bind message supplies 2 parameters, but prepared statement \"\" requires 0"). Named statements,
/// which PgBouncer 1.21+ tracks (max_prepared_statements > 0) and prepares again on whichever server connection a
/// client gets, survive it. Many clients, few server connections, statements with different parameters.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_parameterised_queries_survive_transaction_pooling() {
    if common::pgbouncer().is_none() {
        eprintln!("not through PgBouncer, skipping");
        return;
    }
    let (url, _) = common::fresh("pgb_interleave").await.unwrap();
    let cfg = Cluster { pgbouncer: true, db_max_connections: 4, ..Default::default() };
    let mut tasks = Vec::new();
    for t in 0..12i64 {
        let pool = fiscenvo_asp::pool(&url, &cfg).await.unwrap();
        tasks.push(tokio::spawn(async move {
            let mut errors = Vec::new();
            for i in 0..300i64 {
                let r = match i % 3 {
                    0 => {
                        sqlx::query_scalar::<_, i64>("SELECT $1::int8 + $2::int8")
                            .bind(t)
                            .bind(i)
                            .fetch_one(&pool)
                            .await
                    }
                    1 => sqlx::query_scalar::<_, i64>("SELECT 7::int8").fetch_one(&pool).await,
                    _ => {
                        sqlx::query_scalar::<_, i64>("SELECT length($1::text)::int8 + $2::int8 + $3::int8")
                            .bind("abc")
                            .bind(t)
                            .bind(i)
                            .fetch_one(&pool)
                            .await
                    }
                };
                let expected = match i % 3 {
                    0 => t + i,
                    1 => 7,
                    _ => 3 + t + i,
                };
                match r {
                    Ok(v) if v == expected => {}
                    other => errors.push(format!("{other:?}")),
                }
            }
            errors
        }));
    }
    let mut errors = Vec::new();
    for t in tasks {
        errors.extend(t.await.unwrap());
    }
    assert!(errors.is_empty(), "{} failures, e.g. {:?}", errors.len(), errors.first());
}
