//! Time partitioning of the append-only tables (migration 0005, `asp::partitions`): the conversion of existing
//! tables, rows landing in their month, partitions created ahead, retention dropping whole months (never a month
//! that still holds a retained document's events), finished jobs moving to the history, and the hot queries
//! still using indexes and touching only the months they need (EXPLAIN); and the rules that keep new migrations
//! from holding strong locks on a live database.

mod common;

use fiscenvo_asp::{jobs, partitions, webhooks};
use serde_json::{Value, json};
use sqlx::PgPool;
use time::{Date, Duration, OffsetDateTime};
use uuid::Uuid;

async fn exec(db: &PgPool, sql: &str) {
    sqlx::query(sqlx::AssertSqlSafe(sql.to_string())).execute(db).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
}

async fn client(db: &PgPool) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO clients (id, name) VALUES ($1, 'Falcon Trading')").bind(id).execute(db).await.unwrap();
    id
}

/// A stored document created `age_days` ago, retained until `retain_days` from now (negative: expired).
async fn document(db: &PgPool, client: Uuid, age_days: i32, retain_days: i32) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO documents (id, client_id, direction, state, fta_state, kind, sender, receiver, doctype, process,
                                request_sha256, payload, sbdh_instance_id, created_at, retain_until)
         VALUES ($1, $2, 'outbound', 'sent', 'reported', 'invoice', '0235:1001234567', '0235:1007654321', 'd', 'p',
                 '\\x00', '\\x00', $1::text, now() - make_interval(days => $3), now() + make_interval(days => $4))",
    )
    .bind(id)
    .bind(client)
    .bind(age_days)
    .bind(retain_days)
    .execute(db)
    .await
    .unwrap();
    id
}

async fn event_at(db: &PgPool, doc: Uuid, at: OffsetDateTime) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO document_events (document_id, state, created_at) VALUES ($1, 'sent', $2) RETURNING id",
    )
    .bind(doc)
    .bind(at)
    .fetch_one(db)
    .await
}

async fn partitions_of(db: &PgPool, table: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT partition FROM asp_partitions WHERE parent = $1 ORDER BY lower_bound NULLS FIRST")
        .bind(table)
        .fetch_all(db)
        .await
        .unwrap()
}

fn month_name(table: &str, t: OffsetDateTime) -> String {
    format!("{table}_p{:04}{:02}", t.year(), t.month() as u8)
}

fn first_of_month(t: OffsetDateTime) -> Date {
    t.date().replace_day(1).unwrap()
}

/// `months` whole months before the current one (the first day).
fn months_ago(months: i32) -> Date {
    let mut d = first_of_month(OffsetDateTime::now_utc());
    for _ in 0..months {
        d = (d - Duration::days(1)).replace_day(1).unwrap();
    }
    d
}

fn at(d: Date) -> OffsetDateTime {
    d.midnight().assume_utc() + Duration::hours(12)
}

#[tokio::test]
async fn existing_tables_become_a_legacy_partition_without_losing_or_moving_rows() {
    let db = need_db!(common::empty_db("part_convert").await);
    common::migrate("part_convert", Some(4)).await;
    let c = client(&db).await;
    let doc = document(&db, c, 400, 1500).await;
    for days in [400, 200, 3] {
        exec(&db, &format!("INSERT INTO document_events (document_id, state, created_at) VALUES ('{doc}', 'sent', now() - interval '{days} days')")).await;
        exec(&db, &format!("INSERT INTO transmissions (direction, other_ap, doctype, process, at) VALUES ('tx', 'POP000002', 'd', 'p', now() - interval '{days} days')")).await;
        exec(&db, &format!("INSERT INTO webhook_events (id, client_id, event, payload, created_at) VALUES ('{}', '{c}', 'document.sent', '\\x00', now() - interval '{days} days')", Uuid::new_v4())).await;
    }
    let old_max: i64 = sqlx::query_scalar("SELECT max(id) FROM document_events").fetch_one(&db).await.unwrap();

    common::migrate("part_convert", None).await;

    // Every row is still there, in the legacy partition, nothing copied.
    for table in ["document_events", "transmissions", "webhook_events"] {
        assert_eq!(partitions_of(&db, table).await, [format!("{table}_legacy")]);
        let where_: Vec<(String, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT tableoid::regclass::text, count(*) FROM {table} GROUP BY 1"
        )))
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(where_, [(format!("{table}_legacy"), 3)], "{table}");
    }
    // The months ahead are created by `migrate` and the leader.
    let created = partitions::ensure(&db).await.unwrap();
    assert_eq!(created.len(), 4 * partitions::AHEAD_MONTHS as usize, "{created:?}");
    assert!(partitions::ensure(&db).await.unwrap().is_empty(), "idempotent");

    // New rows: ids continue the old sequence; this month still lands in the legacy partition, later months in
    // their own; beyond the months created ahead there is no partition (what asp_partitions_ahead_days warns of).
    let now = OffsetDateTime::now_utc();
    let new_id = event_at(&db, doc, now).await.unwrap();
    assert!(new_id > old_max);
    let next = at(first_of_month(now) + Duration::days(40));
    event_at(&db, doc, next).await.unwrap();
    let placed: String =
        sqlx::query_scalar("SELECT tableoid::regclass::text FROM document_events WHERE created_at = $1")
            .bind(next)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(placed, month_name("document_events", next));
    let too_far = event_at(&db, doc, now + Duration::days(200)).await.unwrap_err();
    assert!(too_far.to_string().contains("no partition"), "{too_far}");

    // The service's reads see old and new rows together, in order.
    let states: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM document_events WHERE document_id = $1 AND created_at >= now() - interval '401 days' ORDER BY id",
    )
    .bind(doc)
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(states.len(), 5);
    assert!(states.windows(2).all(|w| w[0] < w[1]));

    // Dropping the legacy partition (retention) leaves the sequence and the foreign key working.
    for table in ["document_events", "transmissions", "webhook_events"] {
        exec(&db, &format!("ALTER TABLE {table} DETACH PARTITION {table}_legacy")).await;
        exec(&db, &format!("DROP TABLE {table}_legacy")).await;
    }
    assert!(event_at(&db, doc, next).await.unwrap() > new_id);
    exec(&db, "INSERT INTO transmissions (direction, other_ap, doctype, process, at) VALUES ('rx', 'POP000002', 'd', 'p', now() + interval '40 days')").await;
    let orphan = sqlx::query("INSERT INTO webhook_events (id, client_id, event, payload, created_at) VALUES ($1, $2, 'x', '\\x00', now() + interval '40 days')")
        .bind(Uuid::new_v4())
        .bind(Uuid::new_v4())
        .execute(&db)
        .await
        .unwrap_err();
    assert!(orphan.to_string().contains("foreign key"), "{orphan}");
}

#[tokio::test]
async fn rows_land_in_their_month_and_retention_drops_whole_months_only() {
    let db = need_db!(common::db("part_retention").await);
    common::monthly_partitions(&db, 70).await;
    let c = client(&db).await;
    // Events of a purged document (its row is gone) 69 months ago; of a document still retained (a longer
    // retention or a legal hold) 64 months ago; and of a current one.
    let purged = Uuid::new_v4();
    let held = document(&db, c, 64 * 31, 400).await;
    let current = document(&db, c, 1, 1830).await;
    let samples = [(purged, 69), (held, 64), (current, 0)];
    for (doc, m) in samples {
        event_at(&db, doc, at(months_ago(m))).await.unwrap();
        exec(&db, &format!("INSERT INTO transmissions (direction, other_ap, doctype, process, at) VALUES ('tx', 'POP000002', 'd', 'p', '{}')", at(months_ago(m)).format(&time::format_description::well_known::Rfc3339).unwrap())).await;
    }
    for m in [5, 0] {
        sqlx::query("INSERT INTO webhook_events (id, client_id, event, payload, created_at) VALUES ($1, $2, 'document.sent', '\\x00', $3)")
            .bind(Uuid::new_v4())
            .bind(c)
            .bind(at(months_ago(m)))
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO job_history (id, kind, ref_id, client_id, priority, attempts, max_attempts, reclaims, run_at, created_at, done_at)
                     VALUES ($1, 'send', $2, $3, 5, 1, 10, 0, $4, $4, $4)")
            .bind(m as i64)
            .bind(Uuid::new_v4())
            .bind(c)
            .bind(at(months_ago(m)))
            .execute(&db)
            .await
            .unwrap();
    }
    // Each row is in the partition of its month.
    for table in ["document_events", "transmissions", "webhook_events", "job_history"] {
        let col = partitions::TABLES.iter().find(|t| t.0 == table).unwrap().1;
        let rows: Vec<(String, OffsetDateTime)> =
            sqlx::query_as(sqlx::AssertSqlSafe(format!("SELECT tableoid::regclass::text, {col} FROM {table}")))
                .fetch_all(&db)
                .await
                .unwrap();
        assert!(!rows.is_empty());
        for (p, t) in rows {
            assert_eq!(p, month_name(table, t), "{table}");
        }
    }

    let before: Vec<Vec<String>> =
        futures_util::future::join_all(partitions::TABLES.map(|(t, _)| partitions_of(&db, t))).await;
    let dropped = partitions::drop_expired(&db, 5, 90, true).await.unwrap();

    // Documents' records: kept 5 x 366 days (about 60 months): months 70..61 go, except the one still holding
    // a retained document's events.
    let events = partitions_of(&db, "document_events").await;
    assert!(!events.contains(&month_name("document_events", at(months_ago(69)))));
    assert!(events.contains(&month_name("document_events", at(months_ago(64)))), "a retained document's month stays");
    assert!(events.contains(&month_name("document_events", at(months_ago(59)))));
    let tx = partitions_of(&db, "transmissions").await;
    assert!(!tx.contains(&month_name("transmissions", at(months_ago(64)))));
    assert!(tx.contains(&month_name("transmissions", at(months_ago(59)))));
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM document_events WHERE document_id = ANY($1)")
        .bind(vec![held, current])
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(n, 2, "retained documents keep their events");
    // Operational records: 90 days.
    for table in ["webhook_events", "job_history"] {
        let left = partitions_of(&db, table).await;
        assert!(!left.contains(&month_name(table, at(months_ago(5)))), "{table}");
        assert!(left.contains(&month_name(table, at(months_ago(2)))), "{table}");
        assert!(left.contains(&month_name(table, at(months_ago(0)))), "{table}");
    }
    let total_before: usize = before.iter().map(Vec::len).sum();
    let total_after: usize = futures_util::future::join_all(partitions::TABLES.map(|(t, _)| partitions_of(&db, t)))
        .await
        .iter()
        .map(Vec::len)
        .sum();
    assert_eq!(total_before - total_after, dropped.len());
    assert!(partitions::drop_expired(&db, 5, 90, true).await.unwrap().is_empty(), "nothing left to drop");

    // Once the held document is purged, its month goes too.
    exec(&db, &format!("DELETE FROM documents WHERE id = '{held}'")).await;
    assert_eq!(
        partitions::drop_expired(&db, 5, 90, true).await.unwrap(),
        [month_name("document_events", at(months_ago(64)))]
    );
}

#[tokio::test]
async fn the_purge_drops_months_after_the_documents_and_the_leader_keeps_partitions_ahead() {
    let env = need_db!(common::setup_with("part_purge", |c| c.purge_expired = true).await);
    let db = env.st.db.clone();
    common::monthly_partitions(&db, 90).await;
    let c = client(&db).await;
    let expired = document(&db, c, 89 * 31, -1).await;
    event_at(&db, expired, at(months_ago(89))).await.unwrap();
    // A finished job ten days old leaves the queue for the history; a recent one and an open one stay.
    for (age, done) in [(10, true), (1, true), (0, false)] {
        sqlx::query("INSERT INTO jobs (kind, ref_id, max_attempts, done_at, created_at) VALUES ('webhook', $1, 5, CASE WHEN $2 THEN now() - make_interval(days => $3) END, now() - make_interval(days => $3))")
            .bind(Uuid::new_v4())
            .bind(done)
            .bind(age)
            .execute(&db)
            .await
            .unwrap();
    }

    assert_eq!(fiscenvo_asp::archive::purge_expired(&env.st).await.unwrap(), 1);
    assert!(!partitions_of(&db, "document_events").await.contains(&month_name("document_events", at(months_ago(89)))));

    // The leader's "partitions" task: months ahead, finished jobs moved.
    exec(&db, "INSERT INTO leader_leases (name, holder, token, expires_at) VALUES ('periodic', 'me', 7, now() + interval '1 minute')").await;
    let mut st = env.st.clone();
    st.instance = "me".into();
    let task = fiscenvo_asp::periodic::TASKS.iter().find(|t| t.name == "partitions").unwrap();
    assert!(fiscenvo_asp::periodic::run_task(&st, task, 7, fiscenvo_asp::now_secs()).await.unwrap());
    let (queue, history): (i64, i64) =
        sqlx::query_as("SELECT (SELECT count(*) FROM jobs), (SELECT count(*) FROM job_history)")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!((queue, history), (2, 1));
    let q = fiscenvo_asp::metrics::queue(&db, std::time::Duration::from_secs(900), std::time::Duration::from_secs(600))
        .await
        .unwrap();
    assert!(q.partitions_ahead_days > 85.0, "{}", q.partitions_ahead_days);
    let text = env.st.metrics.render("worker", Some(q));
    assert!(text.contains("asp_partitions_ahead_days "), "{text}");
}

/// An export or a report over a table of events, on the day when its next month is due.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_long_read_delays_the_months_of_its_table_only_and_nobody_waits_long_behind_them() {
    let db = need_db!(common::db("part_long_read").await);
    partitions::ensure(&db).await.unwrap();
    let later = OffsetDateTime::now_utc() + Duration::days(32);
    let mut read = db.begin().await.unwrap();
    sqlx::query("SELECT count(*) FROM document_events").execute(&mut *read).await.unwrap();
    let waiting = tokio::spawn({
        let db = db.clone();
        async move { partitions::ensure_at(&db, later).await }
    });
    let started = std::time::Instant::now();
    while !waiting.is_finished() {
        event_at(&db, Uuid::new_v4(), OffsetDateTime::now_utc()).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let took = started.elapsed();
    assert!(took < std::time::Duration::from_secs(4), "inserts waited behind the maintenance: {took:?}");
    let e = waiting.await.unwrap().unwrap_err();
    assert!(e.to_string().contains("lock timeout"), "{e}");
    // The other tables have theirs; this one gets it at the next try once the read has ended.
    drop(read);
    let created = partitions::ensure_at(&db, later).await.unwrap();
    assert!(!created.is_empty() && created.iter().all(|name| name.starts_with("document_events_p")), "{created:?}");
}

/// The scan nodes of an EXPLAIN (FORMAT JSON) plan: (node type, relation).
fn scans(plan: &Value, out: &mut Vec<(String, String)>) {
    // A bitmap heap scan reads what its child, a bitmap index scan, found: index use.
    if let Some(rel) = plan.get("Relation Name").and_then(Value::as_str) {
        out.push((plan["Node Type"].as_str().unwrap_or_default().to_string(), rel.to_string()));
    }
    for p in plan.get("Plans").and_then(Value::as_array).into_iter().flatten() {
        scans(p, out);
    }
}

fn uses_index(node: &str) -> bool {
    node.contains("Index") || node == "Bitmap Heap Scan"
}

type Q<'a> = sqlx::query::Query<'a, sqlx::Postgres, sqlx::postgres::PgArguments>;

/// The scan nodes of `EXPLAIN (FORMAT JSON) …`, run with its parameters (planned with their values).
async fn explain(db: &PgPool, q: Q<'_>) -> Vec<(String, String)> {
    use sqlx::Row;
    let v: Value = q.fetch_one(db).await.unwrap().get(0);
    let mut out = Vec::new();
    scans(&v[0]["Plan"], &mut out);
    out
}

#[tokio::test]
async fn hot_queries_use_indexes_and_touch_only_their_months() {
    let db = need_db!(common::db("part_explain").await);
    common::monthly_partitions(&db, 6).await;
    let c = client(&db).await;
    // 3 000 documents with 10 events each over the last six months, 60 000 transmissions, 30 000 webhook events,
    // 30 000 finished jobs in the history.
    exec(&db, &format!(
        "INSERT INTO documents (id, client_id, direction, state, fta_state, kind, sender, receiver, doctype, process, request_sha256, payload, sbdh_instance_id, created_at, retain_until)
         SELECT gen_random_uuid(), '{c}', 'outbound', 'sent', 'reported', 'invoice', 's', 'r', 'd', 'p', '\\x00', '\\x00', g::text,
                now() - make_interval(days => (g % 180)), now() + interval '5 years'
         FROM generate_series(1, 3000) g")).await;
    exec(
        &db,
        "INSERT INTO document_events (document_id, state, created_at)
               SELECT d.id, 'sent', d.created_at + make_interval(secs => e) FROM documents d, generate_series(1, 10) e",
    )
    .await;
    exec(&db, "INSERT INTO transmissions (direction, other_ap, doctype, process, at)
               SELECT 'tx', 'POP000002', 'd', 'p', now() - make_interval(secs => g * 259) FROM generate_series(1, 60000) g").await;
    exec(&db, &format!("INSERT INTO webhook_events (id, client_id, event, payload, created_at)
               SELECT gen_random_uuid(), '{c}', 'document.sent', '\\x00', now() - make_interval(secs => g * 518) FROM generate_series(1, 30000) g")).await;
    exec(&db, &format!("INSERT INTO job_history (id, kind, ref_id, client_id, priority, attempts, max_attempts, reclaims, run_at, created_at, done_at)
               SELECT g, 'send', gen_random_uuid(), '{c}', 5, 1, 10, 0, now(), now(), now() - make_interval(secs => g * 518) FROM generate_series(1, 30000) g")).await;
    // These tables only: the other tests' schemas are in this database, and one building an index concurrently would
    // wait for us as we do for it.
    exec(&db, "ANALYZE documents, document_events, transmissions, webhook_events, job_history").await;
    // The months with enough rows for an index to pay: the first and the last month hold a few days' rows on some
    // days of the month, and reading such a small table whole is the right plan.
    let full: Vec<String> = sqlx::query_scalar(
        "SELECT relname::text FROM pg_class WHERE relnamespace = current_schema()::regnamespace AND relkind = 'r' AND reltuples >= 1000",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    let filled = |rel: &str| full.iter().any(|f| f == rel);

    // The month before last, once for every query: another month may begin meanwhile.
    let (start, end) = (months_ago(2), months_ago(1));
    // A document's events (pipeline::document, archive::export): the document_id index, only the months from the
    // document's creation on.
    let (doc, created): (Uuid, OffsetDateTime) = sqlx::query_as(
        // Of the month before last, whatever today's day of the month (a day after its start: the query's slack).
        "SELECT id, created_at FROM documents WHERE created_at >= $1 AND created_at < $2 LIMIT 1",
    )
    .bind(at(start) + Duration::days(1))
    .bind(end.midnight().assume_utc())
    .fetch_one(&db)
    .await
    .unwrap();
    let plan = explain(
        &db,
        sqlx::query("EXPLAIN (FORMAT JSON) SELECT state, detail, created_at FROM document_events WHERE document_id = $1 AND created_at >= $2 ORDER BY id")
            .bind(doc)
            .bind(created - Duration::days(1)),
    )
    .await;
    let filled_scans: Vec<_> = plan.iter().filter(|(_, r)| filled(r)).collect();
    assert!(!filled_scans.is_empty() && filled_scans.len() <= 3, "{plan:?}");
    assert!(filled_scans.iter().all(|(n, _)| uses_index(n)), "{plan:?}");
    let its = month_name("document_events", created);
    let older = |r: &str| r.starts_with("document_events_p") && r < its.as_str();
    assert!(!plan.iter().any(|(_, r)| older(r)), "older months pruned: {plan:?}");

    // A month of transmissions (Peppol Reporting): exactly that month's partition.
    let plan = explain(
        &db,
        sqlx::query("EXPLAIN (FORMAT JSON) SELECT direction, other_ap FROM transmissions WHERE at >= $1 AND at < $2")
            .bind(start.midnight().assume_utc())
            .bind(end.midnight().assume_utc()),
    )
    .await;
    assert_eq!(
        plan.iter().map(|(_, r)| r.as_str()).collect::<Vec<_>>(),
        [month_name("transmissions", at(start))],
        "{plan:?}"
    );

    // A webhook event by id (webhooks::deliver): the primary key in every month, no sequential scan.
    let id: Uuid = sqlx::query_scalar("SELECT id FROM webhook_events LIMIT 1").fetch_one(&db).await.unwrap();
    let plan = explain(
        &db,
        sqlx::query("EXPLAIN (FORMAT JSON) SELECT event, payload FROM webhook_events WHERE id = $1").bind(id),
    )
    .await;
    assert!(plan.iter().filter(|(_, r)| filled(r)).count() >= 6, "{plan:?}");
    assert!(plan.iter().filter(|(_, r)| filled(r)).all(|(n, _)| uses_index(n)), "{plan:?}");

    // The document that a received one repeats (pipeline::store_inbound).
    exec(&db, "UPDATE documents SET direction = 'inbound', number = sbdh_instance_id").await;
    exec(&db, "ANALYZE documents").await;
    let repeats = "EXPLAIN (FORMAT JSON) SELECT id FROM documents WHERE client_id = $1 AND direction = 'inbound' AND number = $2 ORDER BY created_at LIMIT 1";
    let plan = explain(&db, sqlx::query(repeats).bind(c).bind("7")).await;
    assert!(plan.iter().all(|(n, _)| uses_index(n)), "{plan:?}");

    // The next job that waits for somebody who answers (jobs::answers), among those that are due and those that wait for another.
    exec(&db, "INSERT INTO jobs (kind, ref_id, max_attempts, run_at, waits_for, wake_from)
               SELECT 'send', gen_random_uuid(), 22, now() + make_interval(mins => g - 10000), 'ap:' || g % 2, now() FROM generate_series(1, 20000) g").await;
    exec(&db, "ANALYZE jobs").await;
    let waits = "EXPLAIN (FORMAT JSON) SELECT id FROM jobs WHERE waits_for = $1 AND done_at IS NULL AND run_at > now() AND run_at > wake_from
                  ORDER BY run_at LIMIT 2 FOR UPDATE SKIP LOCKED";
    let plan = explain(&db, sqlx::query(waits).bind("ap:1")).await;
    assert!(plan.iter().all(|(n, _)| n == "Index Scan"), "{plan:?}");
    // Whether anybody does (jobs::housekeeping), also when the answer is no.
    exec(&db, "UPDATE jobs SET wake_from = 'infinity'").await;
    let anybody = format!("EXPLAIN (FORMAT JSON) {}", fiscenvo_asp::jobs::SOMEBODY_WAITS);
    let plan: Value = sqlx::query_scalar(sqlx::AssertSqlSafe(anybody)).fetch_one(&db).await.unwrap();
    assert!(plan.to_string().contains("jobs_to_wake"), "{plan:#}");

    // A job's history by its object.
    let plan = explain(
        &db,
        sqlx::query("EXPLAIN (FORMAT JSON) SELECT kind, last_error FROM job_history WHERE ref_id = $1")
            .bind(Uuid::new_v4()),
    )
    .await;
    assert!(plan.iter().filter(|(_, r)| filled(r)).count() >= 6, "{plan:?}");
    assert!(plan.iter().filter(|(_, r)| filled(r)).all(|(n, _)| uses_index(n)), "{plan:?}");
}

fn plan_nodes(plan: &Value, out: &mut Vec<(String, Option<String>, Option<String>)>) {
    out.push((
        plan["Node Type"].as_str().unwrap_or_default().to_string(),
        plan.get("Relation Name").and_then(Value::as_str).map(str::to_string),
        plan.get("Index Name").and_then(Value::as_str).map(str::to_string),
    ));
    for p in plan.get("Plans").and_then(Value::as_array).into_iter().flatten() {
        plan_nodes(p, out);
    }
}

#[tokio::test]
async fn acceptance_job_lookup_uses_jobs_transmission_lookup_index() {
    use sqlx::Row;
    let db = need_db!(common::db("part_accept_idx").await);
    let c = client(&db).await;
    let target = Uuid::new_v4();
    // Populate retained completed jobs and open jobs so the planner reflects a busy queue.
    exec(
        &db,
        &format!(
            "INSERT INTO jobs (kind, ref_id, client_id, priority, attempts, max_attempts, run_at, created_at, done_at, last_error)
             SELECT CASE WHEN g % 3 = 0 THEN 'report' WHEN g % 3 = 1 THEN 'send' ELSE 'mls' END,
                    gen_random_uuid(), '{c}', 1, 1, 14, now(),
                    now() - make_interval(secs => g * 30),
                    CASE WHEN g <= 9900 THEN now() - make_interval(secs => g * 30) END,
                    CASE WHEN g % 20 = 0 THEN 'timeout' END
               FROM generate_series(1, 10000) g"
        ),
    )
    .await;
    exec(
        &db,
        &format!(
            "INSERT INTO jobs (kind, ref_id, client_id, priority, attempts, max_attempts, run_at, created_at, done_at, last_error)
             VALUES ('send', '{target}', '{c}', 1, 1, 14, now(), now() - interval '1 minute', now() - interval '1 minute', 'timeout'),
                    ('send', '{target}', '{c}', 1, 1, 14, now(), now(), NULL, NULL)"
        ),
    )
    .await;
    exec(&db, "ANALYZE jobs").await;

    let v: Value = sqlx::query(
        "EXPLAIN (FORMAT JSON)
         SELECT done_at IS NOT NULL AND last_error IS NOT NULL
           FROM jobs
          WHERE kind = $1 AND ref_id = $2
          ORDER BY (done_at IS NULL) DESC, id DESC
          LIMIT 1
          FOR UPDATE",
    )
    .bind("send")
    .bind(target)
    .fetch_one(&db)
    .await
    .unwrap()
    .get(0);
    let mut nodes = Vec::new();
    plan_nodes(&v[0]["Plan"], &mut nodes);
    assert!(
        !nodes.iter().any(|(node, rel, _)| node == "Seq Scan" && rel.as_deref() == Some("jobs")),
        "acceptance lookup must not sequentially scan jobs: {nodes:?}"
    );
    assert!(
        !nodes.iter().any(|(node, _, _)| node == "Sort"),
        "acceptance lookup must satisfy ordering from the index without sorting: {nodes:?}"
    );
    assert!(
        nodes.iter().any(|(node, rel, idx)| {
            node.contains("Index")
                && rel.as_deref() == Some("jobs")
                && idx.as_deref() == Some("jobs_transmission_lookup")
        }),
        "acceptance lookup must use jobs_transmission_lookup index: {nodes:?}"
    );
}

/// The queue was empty when PostgreSQL took its statistics, and each session keeps the plans that it made in the quiet
/// hours after. Then a backlog arrives: no statement about a few jobs may read them all. The indexes of the open jobs
/// look equally good until then, and which one is taken depends on what the finished jobs were (`kind` and `priority`:
/// SQL, of the g-th).
async fn backlog_after_a_quiet_time(schema: &str, kind: &str, priority: &str) {
    let env = need_db!(common::setup(schema).await);
    let (_, (client, key)) = env.seller_and_buyer().await;
    // Everything about jobs in one session, which can be asked what it has read (so past PgBouncer).
    let (service, direct) = common::url_for(schema).unwrap();
    let db = sqlx::postgres::PgPoolOptions::new().max_connections(1).connect(&direct.unwrap_or(service)).await.unwrap();
    exec(&db, "ALTER TABLE jobs SET (autovacuum_enabled = false)").await;
    let finished = format!(
        "INSERT INTO jobs (kind, ref_id, client_id, priority, attempts, max_attempts, done_at)
         SELECT {kind}, gen_random_uuid(), md5((g % 10)::text)::uuid, {priority}, 1, 15, now()
           FROM generate_series(1, 50000) g"
    );
    exec(&db, &finished).await;
    exec(&db, "ANALYZE jobs").await;

    // A worker, the API and the access point.
    let mut cfg = (*env.st.cfg).clone();
    cfg.cluster.job_lease = std::time::Duration::from_millis(300);
    let st = fiscenvo_asp::AppState::with_pool(cfg, db.clone()).unwrap();
    let ((api_l, api), (ap_l, ap)) = (common::bind().await, common::bind().await);
    common::serve(api_l, fiscenvo_asp::api_app(st.clone()));
    common::serve(ap_l, fiscenvo_asp::ap::as4_router(st.clone()));
    let env = common::Env { st: st.clone(), api, as4: format!("{ap}/as4"), ..env };

    // The client's endpoint takes longer than a third of a lease, so that each delivery renews its own.
    let (hook_l, hook) = common::bind().await;
    let slow = async || tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    common::serve(hook_l, axum::Router::new().route("/hook", axum::routing::post(slow)));
    let hook = json!({ "url": format!("{hook}/hook") });
    assert_eq!(env.call(&key, reqwest::Method::PUT, "/v1/webhook", Some(hook)).await.0, 200);
    let peer = peppol::testpki::self_signed_credentials("POP000555");
    let receive = async |xml: &str| -> Uuid {
        let h = common::invoice_header(common::SELLER, common::BUYER, &Uuid::new_v4().to_string());
        let (code, answer) = env.as4_send(&peer, &h, xml, &common::new_message_id()).await;
        assert!(code == 200 && answer.contains("Receipt"), "{answer}");
        let id = "SELECT id FROM documents WHERE sbdh_instance_id = $1";
        sqlx::query_scalar(id).bind(&h.instance_id).fetch_one(&db).await.unwrap()
    };
    let acknowledged = format!("/v1/documents/{}/acknowledge", receive(&common::invoice(1)).await);

    let read = async || -> i64 {
        // (What the session has counted shows after this statement.)
        sqlx::query("SELECT pg_stat_force_next_flush()").execute(&db).await.unwrap();
        let blocks = "SELECT heap_blks_hit + heap_blks_read + idx_blks_hit + idx_blks_read FROM pg_statio_user_tables
                       WHERE relid = 'jobs'::regclass";
        sqlx::query_scalar(blocks).fetch_one(&db).await.unwrap()
    };
    // (PostgreSQL keeps a plan from the sixth time on.)
    for backlog in [false, false, false, false, false, false, true] {
        for _ in 0..2 {
            let mut conn = db.acquire().await.unwrap();
            webhooks::emit_in(&mut conn, &st, client, "document.updated", json!({})).await.unwrap();
        }
        if backlog {
            // A third of it is due, of ten clients, a third waits for the endpoint to answer, and a third has been woken by
            // an answer and is due before that.
            let backlog = format!(
                "INSERT INTO jobs (kind, ref_id, client_id, priority, max_attempts, run_at, waits_for, wake_from)
                 SELECT 'webhook', gen_random_uuid(), md5((g % 10)::text)::uuid, 5, 15,
                        now() + (g % 3) * interval '1 hour', 'client:{client}:webhook',
                        CASE g % 3 WHEN 1 THEN 'infinity' ELSE now() END
                   FROM generate_series(1, 30000) g"
            );
            exec(&db, &backlog).await;
        }
        let mut before = read().await;
        let mut few = async |what: &str| {
            let now = read().await;
            assert!(!backlog || now - before < 1000, "{what}: {} blocks", now - before);
            before = now;
        };
        let claimed = jobs::claim(&st, 16).await.unwrap();
        few("claiming 16 jobs").await;
        for job in claimed {
            jobs::run_one(&st, job).await;
        }
        few("renewing, finishing and waking").await;
        env.get(&key, "/v1/webhook/deliveries").await;
        few("listing the deliveries").await;
        env.call(&key, reqwest::Method::POST, &acknowledged, None).await;
        few("acknowledging a document").await;
        // The status message about a refused document waits until its receipt is out.
        let refused =
            receive(&common::invoice(2).replace(">1050.00</cbc:PayableAmount>", ">1.00</cbc:PayableAmount>")).await;
        let released = "SELECT run_at <= now() FROM jobs WHERE kind = 'mls' AND ref_id = $1";
        while !sqlx::query_scalar::<_, bool>(released).bind(refused).fetch_one(&db).await.unwrap() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        few("releasing a status message").await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_backlog_after_a_quiet_time_and_one_kind_of_job_is_not_read_through_for_each() {
    backlog_after_a_quiet_time("part_quiet_kind", "'webhook'", "g % 4").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_backlog_after_a_quiet_time_and_one_priority_is_not_read_through_for_each() {
    backlog_after_a_quiet_time("part_quiet_priority", "(ARRAY['mls', 'send', 'webhook'])[1 + g % 3]", "3").await;
}

#[tokio::test]
async fn invoice_numbers_migrate_on_top_of_0006_keeping_old_duplicates_and_refusing_new_ones() {
    let db = need_db!(common::empty_db("part_numbers").await);
    common::migrate("part_numbers", Some(6)).await;
    let c = client(&db).await;
    for _ in 0..2 {
        let d = document(&db, c, 10, 1500).await;
        // A fixed day before 0010's fixed cut-off (2026-12-16): an age in days would move past it.
        exec(&db, &format!("UPDATE documents SET number = 'INV-1', created_at = '2026-12-01' WHERE id = '{d}'")).await;
    }
    common::migrate("part_numbers", None).await;
    // The old pair stays; a new document may reuse the number once (the old ones are outside the index), not twice.
    let number = |d: Uuid| sqlx::query("UPDATE documents SET number = 'INV-1' WHERE id = $1").bind(d).execute(&db);
    number(document(&db, c, 0, 1500).await).await.unwrap();
    let e = number(document(&db, c, 0, 1500).await).await.unwrap_err();
    assert!(e.to_string().contains("documents_outbound_number"), "{e}");
}

/// Migrations from this one on must apply to a live database without long strong locks (the earlier ones are for
/// an empty database, a fresh installation).
const FIRST_GUARDED_MIGRATION: u32 = 9;

/// From this migration on, a migration that runs in a transaction takes strong locks on one existing table at most.
/// Locks taken one after another are all held to the end of the transaction, in the file's order: with a second
/// table the migration holds the first while it waits for the second (every query on the first waits too), and
/// a service that locks them the other way round (a worker: `jobs`, then `participants`) deadlocks with it. One
/// table per file; several files apply one after another.
const FIRST_ONE_TABLE_MIGRATION: u32 = 19;

/// The existing tables a transactional migration takes strong locks on (`ALTER TABLE`, `LOCK TABLE`, `DROP` or
/// `TRUNCATE` of a table, a trigger, and `DROP INDEX`, which locks the index's table, named here by the index).
fn strongly_locked(sql: &str) -> Vec<String> {
    if sql.starts_with("-- no-transaction") {
        return vec![];
    }
    let code: String = sql.lines().map(|l| l.split("--").next().unwrap_or("")).collect::<Vec<_>>().join(" ");
    let statements: Vec<String> =
        code.to_lowercase().split(';').map(|s| s.split_whitespace().collect::<Vec<_>>().join(" ")).collect();
    let word_after = |s: &str, prefix: &str| -> Option<String> {
        let rest = s.strip_prefix(prefix)?;
        let rest = rest.trim_start_matches("if exists ").trim_start_matches("only ");
        rest.split([' ', '(']).next().map(str::to_string)
    };
    let created: Vec<String> = statements.iter().filter_map(|s| word_after(s, "create table ")).collect();
    let mut tables: Vec<String> = Vec::new();
    for s in &statements {
        let table = ["alter table ", "lock table ", "drop table ", "truncate table ", "truncate "]
            .iter()
            .find_map(|p| word_after(s, p))
            .or_else(|| word_after(s, "drop index ").map(|i| format!("the table of index {i}")))
            .or_else(|| {
                s.starts_with("create trigger ")
                    .then(|| s.split(" on ").nth(1)?.split(' ').next().map(str::to_string))?
            });
        if let Some(t) = table.filter(|t| !created.contains(t))
            && !tables.contains(&t)
        {
            tables.push(t);
        }
    }
    tables
}

/// Why a migration would hold a strong lock for long on a live database (empty when it would not): no
/// `lock_timeout` (a statement queued behind a long transaction blocks every query behind it), an index built
/// without CONCURRENTLY (which needs `-- no-transaction` and a file of its own: several statements run as one
/// transaction), a foreign key validated at once, or a unique or primary key built in place, on a table the
/// migration did not create.
fn live_lock_hazards(sql: &str) -> Vec<String> {
    let no_tx = sql.starts_with("-- no-transaction");
    let code: String = sql.lines().map(|l| l.split("--").next().unwrap_or("")).collect::<Vec<_>>().join(" ");
    let statements: Vec<String> =
        code.to_lowercase().split(';').map(|s| s.split_whitespace().collect::<Vec<_>>().join(" ")).collect();
    let name_after = |s: &str, words: &[&str]| -> Option<String> {
        let mut rest = s;
        for w in words {
            rest = rest.split_once(&format!("{w} "))?.1;
        }
        let rest =
            rest.trim_start_matches("if not exists ").trim_start_matches("if exists ").trim_start_matches("only ");
        rest.split([' ', '(']).next().map(str::to_string)
    };
    let created: Vec<String> = statements
        .iter()
        .filter(|s| s.starts_with("create table") || s.starts_with("create unlogged table"))
        .filter_map(|s| name_after(s, &["table"]))
        .collect();
    let mut hazards = Vec::new();
    // A file of concurrent index builds runs outside a transaction, one statement each (no room for a SET), and
    // waiting for its lock blocks no writes.
    let only_concurrent = no_tx && statements.iter().filter(|s| !s.is_empty()).all(|s| s.contains(" concurrently "));
    if !code.to_lowercase().contains("lock_timeout") && !only_concurrent {
        hazards.push("no lock_timeout".to_string());
    }
    for s in &statements {
        if s.starts_with("create index") || s.starts_with("create unique index") {
            let table = name_after(s, &["on"]).unwrap_or_default();
            if s.contains(" concurrently ") {
                if !no_tx {
                    hazards.push(format!("CREATE INDEX CONCURRENTLY needs -- no-transaction: {s}"));
                }
            } else if !created.contains(&table) {
                hazards.push(format!("index on {table} built without CONCURRENTLY: {s}"));
            }
        }
        if s.starts_with("alter table") {
            let table = name_after(s, &["table"]).unwrap_or_default();
            if created.contains(&table) {
                continue;
            }
            if (s.contains(" references ") || s.contains("foreign key")) && !s.contains("not valid") {
                hazards.push(format!("foreign key on {table} validated at once (add NOT VALID, then VALIDATE): {s}"));
            }
            if (s.contains("primary key") || s.contains(" unique")) && !s.contains("using index") {
                hazards.push(format!(
                    "key on {table} built in place (build the index CONCURRENTLY, then USING INDEX): {s}"
                ));
            }
        }
    }
    hazards
}

#[test]
fn new_migrations_never_hold_strong_locks_for_long_on_a_live_database() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/migrations");
    let mut checked = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let number: u32 = name.split('_').next().unwrap().parse().unwrap();
        if number < FIRST_GUARDED_MIGRATION {
            continue;
        }
        let sql = std::fs::read_to_string(&path).unwrap();
        let hazards = live_lock_hazards(&sql);
        assert!(hazards.is_empty(), "{name}: {hazards:#?}");
        if number >= FIRST_ONE_TABLE_MIGRATION {
            let tables = strongly_locked(&sql);
            assert!(tables.len() <= 1, "{name} takes strong locks on several tables in one transaction: {tables:?}");
        }
        checked += 1;
    }
    assert!(checked > 0);
    // The pattern the one-table rule catches (0017's), and what it lets through.
    let several = "SET LOCAL lock_timeout = '5s'; DROP INDEX participants_value; ALTER INDEX participants_value_live RENAME TO participants_value;
                   ALTER TABLE clients VALIDATE CONSTRAINT clients_partner_id_fkey; ALTER TABLE jobs ADD COLUMN peer_refused boolean NOT NULL DEFAULT false;";
    assert_eq!(strongly_locked(several).len(), 3, "{:?}", strongly_locked(several));
    for one in [
        "SET LOCAL lock_timeout = '5s'; ALTER TABLE clients ADD COLUMN x boolean NOT NULL DEFAULT false; ALTER TABLE clients ADD COLUMN y int;",
        "SET LOCAL lock_timeout = '5s'; CREATE TABLE t (id uuid PRIMARY KEY); ALTER TABLE t ADD COLUMN c int; CREATE TRIGGER g BEFORE UPDATE ON jobs FOR EACH ROW EXECUTE FUNCTION f();",
        "-- no-transaction\nCREATE INDEX CONCURRENTLY a ON jobs (x);\nCREATE INDEX CONCURRENTLY b ON documents (y);",
    ] {
        assert!(strongly_locked(one).len() <= 1, "{one}: {:?}", strongly_locked(one));
    }
    // The patterns the rule catches.
    for (sql, finds) in [
        ("CREATE UNIQUE INDEX jobs_one_open ON jobs (kind, ref_id) WHERE done_at IS NULL;", "lock_timeout"),
        (
            "SET LOCAL lock_timeout = '5s'; CREATE UNIQUE INDEX d ON documents (lower(sender), kind, number);",
            "CONCURRENTLY",
        ),
        ("SET LOCAL lock_timeout = '5s'; CREATE INDEX CONCURRENTLY d ON documents (x);", "no-transaction"),
        (
            "-- no-transaction\nCREATE INDEX CONCURRENTLY d ON documents (x); ALTER TABLE documents ADD COLUMN y int;",
            "lock_timeout",
        ),
        (
            "SET LOCAL lock_timeout = '5s'; ALTER TABLE webhook_events ADD FOREIGN KEY (client_id) REFERENCES clients(id);",
            "NOT VALID",
        ),
        (
            "SET LOCAL lock_timeout = '5s'; ALTER TABLE as4_received ADD PRIMARY KEY (peer_ap, message_id);",
            "USING INDEX",
        ),
    ] {
        assert!(live_lock_hazards(sql).iter().any(|h| h.contains(finds)), "{sql}");
    }
    for fine in [
        "-- no-transaction\n-- an index\nCREATE INDEX CONCURRENTLY d ON documents (x) WHERE sandbox;",
        "SET LOCAL lock_timeout = '5s'; CREATE TABLE t (id uuid PRIMARY KEY, c uuid REFERENCES clients(id)); CREATE INDEX t_c ON t (c);",
        "SET LOCAL lock_timeout = '5s'; ALTER TABLE jobs ADD COLUMN peer_refused boolean NOT NULL DEFAULT false; -- an index: a comment",
        "SET LOCAL lock_timeout = '5s'; ALTER TABLE w ADD CONSTRAINT f FOREIGN KEY (c) REFERENCES clients(id) NOT VALID;",
    ] {
        assert_eq!(live_lock_hazards(fine), Vec::<String>::new(), "{fine}");
    }
}
