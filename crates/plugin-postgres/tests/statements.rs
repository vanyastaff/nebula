//! The plugin against a real PostgreSQL: a row registered through its factory,
//! the actions run through theirs, as the engine does both.
//!
//! Needs `DATABASE_URL` with a password login that may create schemas and
//! roles; without it every test returns early, unless `NEBULA_REQUIRE_POSTGRES`
//! is set.

mod support;

use std::time::Duration;

use nebula_plugin_postgres::AddressPolicy;
use rstest::rstest;
use serde_json::{Value, json};
use support::{Database, Row, detail};

/// The setup, or the end of a test that has no server.
macro_rules! database {
    () => {
        match Database::new().await {
            Some(database) => database,
            None => return,
        }
    };
}

#[tokio::test]
async fn rows_reach_the_next_node_as_objects() {
    let database = database!();
    let row = database.row(json!({})).await;

    let changed = row
        .execute(
            "INSERT INTO orders (id, customer, total) VALUES ($1, $2, $3), (2, 'Bob', 7) \
             RETURNING id, total",
            json!([1, "Ada; DROP TABLE orders; --", "12.50"]),
        )
        .await
        .expect("inserts");
    assert_eq!(
        changed,
        json!({
            "affected": 2,
            "rows": [{"id": 1, "total": "12.50"}, {"id": 2, "total": "7.00"}],
        })
    );

    let read = row
        .query(
            "SELECT id, customer, note FROM orders WHERE total > $1 ORDER BY id",
            json!([10]),
        )
        .await
        .expect("reads");
    assert_eq!(
        read,
        json!({
            "row_count": 1,
            "rows": [{"id": 1, "customer": "Ada; DROP TABLE orders; --", "note": null}],
        })
    );

    let nothing = row
        .execute("DELETE FROM orders WHERE id = 3", json!([]))
        .await
        .expect("runs");
    assert_eq!(nothing, json!({"affected": 0, "rows": []}));
}

/// Each value goes to the server as a parameter and comes back as a column.
#[rstest]
#[case::bool("bool", json!([true, false]), None)]
#[case::int2("int2", json!([-32768, 32767]), None)]
#[case::int4("int4", json!([-2_147_483_648_i64, 2_147_483_647]), None)]
#[case::int8("int8", json!([i64::MIN, i64::MAX]), None)]
#[case::whole_float("int4", json!([5.0, "7"]), Some(json!([5, 7])))]
#[case::oid("oid", json!([4_294_967_295_u32]), None)]
#[case::float4("float4", json!([0.1, -1.5, "NaN"]), None)]
#[case::float8("float8", json!([0.1, 1e300, "-Infinity"]), Some(json!([0.1, 1e300, "-Infinity"])))]
#[case::numeric(
    "numeric",
    json!([
        0, "0.00", "12.50", "-0.0001", "10000", "100000000.00000001", 0.1, 1e25, "1e-9",
        "12345678901234567890.123456789", "NaN", "Infinity", "-Infinity"
    ]),
    Some(json!([
        "0", "0.00", "12.50", "-0.0001", "10000", "100000000.00000001", "0.1",
        "10000000000000000000000000", "0.000000001", "12345678901234567890.123456789", "NaN",
        "Infinity", "-Infinity"
    ]))
)]
#[case::text("text", json!(["", "é\n'\"$1", 5, true]), Some(json!(["", "é\n'\"$1", "5", "true"])))]
#[case::varchar("varchar(3)", json!(["abc"]), None)]
#[case::char("char(3)", json!(["a"]), Some(json!(["a  "])))]
#[case::json("json", json!([{"a": [1, null]}, "text", 5]), None)]
#[case::jsonb("jsonb", json!([{"a": [1, null]}, "text", 5]), None)]
#[case::uuid("uuid", json!(["6f1c3f5e-0b2a-4a53-9d0e-111111111111"]), None)]
#[case::bytea("bytea", json!(["", "AAH/"]), None)]
#[case::date("date", json!(["2026-01-31", "1999-12-31", "infinity", "-infinity"]), None)]
#[case::time("time", json!(["08:30:00", "23:59:59.999999"]), None)]
#[case::timestamp(
    "timestamp",
    json!(["2026-01-31T08:30:00", "1970-01-01 00:00:00.5", "infinity"]),
    Some(json!(["2026-01-31T08:30:00", "1970-01-01T00:00:00.500", "infinity"]))
)]
#[case::timestamptz(
    "timestamptz",
    json!(["2026-01-31T08:30:00+02:00", "2026-01-31T08:30:00.000001Z", "-infinity"]),
    Some(json!(["2026-01-31T06:30:00Z", "2026-01-31T08:30:00.000001Z", "-infinity"]))
)]
#[case::enumeration("mood", json!(["good", "bad"]), None)]
#[case::domain("positive", json!([5]), None)]
#[case::list("int4[]", json!([[], [1, null, 3]]), None)]
#[case::texts("text[]", json!([["a", "b,c", ""]]), None)]
#[case::moods("mood[]", json!([["good"]]), None)]
#[case::documents("jsonb[]", json!([[{"a": 1}, [2]]]), None)]
#[tokio::test]
async fn a_value_keeps_its_meaning(
    #[case] ty: &str,
    #[case] values: Value,
    #[case] comes_back: Option<Value>,
) {
    let database = database!();
    let row = database.row(json!({})).await;
    let expected = comes_back.unwrap_or_else(|| values.clone());

    for (value, expected) in values
        .as_array()
        .expect("values")
        .iter()
        .zip(expected.as_array().expect("values"))
    {
        let read = row
            .query(&format!("SELECT $1::{ty} AS it"), json!([value]))
            .await
            .unwrap_or_else(|error| panic!("{ty} {value}: {error}"));
        assert_eq!(&read["rows"][0]["it"], expected, "{ty} {value}");
        // The server reads the same out of it as out of a literal.
        if let Value::String(text) = expected {
            let same = row
                .query(
                    &format!("SELECT $1::{ty} IS NOT DISTINCT FROM ($2::text)::{ty} AS it"),
                    json!([value, text]),
                )
                .await;
            if ty != "json" && ty != "jsonb" && ty != "bytea" {
                assert_eq!(same.expect("compares")["rows"][0]["it"], true, "{ty}");
            }
        }
    }
    let null = row
        .query(&format!("SELECT $1::{ty} AS it"), json!([null]))
        .await
        .expect("reads");
    assert_eq!(null["rows"][0]["it"], Value::Null, "{ty}");
}

#[rstest]
#[case::midnight("SELECT time '24:00' AS it", json!("24:00:00"))]
#[case::matrix("SELECT ARRAY[[1,2],[3,4]] AS it", json!([[1, 2], [3, 4]]))]
#[case::small_and_padded("SELECT 0.00001234::numeric(12,8) AS it", json!("0.00001234"))]
#[case::large_and_round("SELECT 120000000000::numeric AS it", json!("120000000000"))]
#[case::numeric_infinity("SELECT '-Infinity'::numeric AS it", json!("-Infinity"))]
#[case::cast("SELECT interval '1 day'::text AS it", json!("1 day"))]
#[tokio::test]
async fn an_answer_of_the_server_is_read(#[case] sql: &str, #[case] expected: Value) {
    let database = database!();
    let row = database.row(json!({})).await;
    let read = row.query(sql, json!([])).await.expect("reads");
    assert_eq!(read["rows"][0]["it"], expected);
}

/// What the author of a node can put right is said about the node's input, with
/// the place and without a word of the server's.
#[rstest]
#[case::syntax("SELECT FROM WHERE", json!([]), "sql", "syntax error (SQLSTATE 42601), at character 13")]
#[case::column("SELECT id, nope FROM orders", json!([]), "sql", "42703), at character 12")]
#[case::table("SELECT * FROM nope", json!([]), "sql", "42P01), at character 15")]
#[case::two("SELECT 1; SELECT 2", json!([]), "sql", "42601")]
#[case::literal("SELECT 'secret'::int", json!([]), "sql", "22P02), at character 8")]
#[case::unclear("SELECT $1 IS NULL", json!([1]), "sql", "$1::text")]
#[case::same_name("SELECT 1 AS a, 2 AS b, 3 AS a", json!([]), "sql", "columns 1 and 3")]
#[case::no_form("SELECT 1 AS a, now() - now() AS b", json!([]), "sql", "column 2")]
#[case::too_few("SELECT $1::int + $2::int AS a", json!([1]), "parameters", "has 2 parameters, the node gives 1")]
#[case::not_a_number("SELECT $1::int + $2::int AS a", json!([1, "secret"]), "parameters", "parameter $2 has to be a whole number")]
#[case::too_large("SELECT $1::int2 AS a", json!([32768]), "parameters", "parameter $1")]
#[case::zoneless("SELECT $1::timestamptz AS a", json!(["2026-01-31T08:30:00"]), "parameters", "with its offset")]
#[case::other_type("SELECT $1::inet = $1::inet AS a", json!(["10.0.0.1"]), "parameters", "$1::text::the_type")]
#[case::not_a_list("SELECT $1::int[] AS a", json!([1]), "parameters", "a list")]
#[tokio::test]
async fn a_mistake_in_the_node_is_named(
    #[case] sql: &str,
    #[case] parameters: Value,
    #[case] field: &str,
    #[case] says: &str,
) {
    let database = database!();
    let row = database.row(json!({})).await;

    let error = row.execute(sql, parameters).await.expect_err("refused");

    assert!(error.is_fatal(), "{error}");
    let text = detail(&error);
    assert!(text.contains(says), "{text}");
    assert!(text.contains(field), "{text}");
    for quoted in ["nope", "WHERE", "secret"] {
        assert!(!text.contains(quoted), "{text}");
    }
    row.query("SELECT 1 AS a", json!([]))
        .await
        .expect("goes on");
    assert_eq!(row.connections().await, 1, "on the same connection");
}

/// What fails while it runs fails the node, and nothing of it stays.
#[rstest]
#[case::duplicate(
    "INSERT INTO orders VALUES (1, 'x', 1), (1, 'secret', 1)",
    "23505",
    false
)]
#[case::missing("INSERT INTO orders (id) VALUES (1)", "23502", false)]
#[case::check("INSERT INTO orders VALUES (1, 'secret', -1)", "23514", false)]
#[case::deferred("INSERT INTO lines VALUES (7)", "23503", false)]
#[case::division(
    "INSERT INTO orders SELECT 1, 'x', 1 / (count(*) - count(*)) FROM orders",
    "22012",
    false
)]
#[case::conflict("SELECT pg_temp.fail('40001')", "40001", true)]
#[case::not_in_a_transaction("VACUUM orders", "25001", false)]
#[tokio::test]
async fn a_failed_statement_changes_nothing(
    #[case] sql: &str,
    #[case] code: &str,
    #[case] repeat: bool,
) {
    let database = database!();
    let row = database.row(json!({})).await;
    let sql = sql.replace("pg_temp.fail", &format!("{}.fail", database.schema));

    let error = row.execute(&sql, json!([])).await.expect_err("fails");

    let text = detail(&error);
    assert!(text.contains(code), "{text}");
    assert!(!text.contains("secret"), "{text}");
    assert_eq!(error.is_retryable(), repeat, "{error}");
    assert_eq!(database.count("orders").await, 0);
    assert_eq!(database.count("lines").await, 0);
    row.query("SELECT 1 AS a", json!([]))
        .await
        .expect("goes on");
    assert_eq!(row.connections().await, 1, "on the same connection");
}

#[rstest]
#[case::insert("INSERT INTO orders VALUES (1, 'x', 1)")]
#[case::hidden(
    "WITH new AS (INSERT INTO orders VALUES (1, 'x', 1) RETURNING id) SELECT id FROM new"
)]
#[case::in_a_function("SELECT SCHEMA.add_order()")]
#[case::ddl("DROP TABLE lines")]
#[tokio::test]
async fn a_query_cannot_change_data(#[case] sql: &str) {
    let database = database!();
    let row = database.row(json!({})).await;
    let sql = sql.replace("SCHEMA", &database.schema);

    let error = row.query(&sql, json!([])).await.expect_err("refused");
    assert!(detail(&error).contains("25006"), "{error}");
    assert_eq!(database.count("orders").await, 0);

    row.execute(&sql, json!([])).await.expect("this one may");
}

/// One after another gets the same connection, and nothing of the one before.
#[tokio::test]
async fn a_connection_is_shared_and_clean() {
    let database = database!();
    let row = database.row(json!({})).await;
    let pid = "SELECT pg_backend_pid() AS pid";
    let first = row.query(pid, json!([])).await.expect("reads");

    for leaves in [
        "SET search_path = pg_catalog",
        "SET statement_timeout = 1",
        "SELECT pg_advisory_lock(42)::text AS it",
        "CREATE TEMP TABLE orders (id int)",
        "PREPARE sqlx_s_1 AS SELECT 1",
        "DEALLOCATE ALL",
        "LISTEN orders",
        "DECLARE c CURSOR WITH HOLD FOR SELECT 1",
        "COMMIT",
        "ROLLBACK",
    ] {
        row.execute(leaves, json!([]))
            .await
            .unwrap_or_else(|error| panic!("{leaves}: {error}"));
        let clean = row
            .query(
                "SELECT current_setting('search_path') AS path,
                        current_setting('statement_timeout') AS bound,
                        (SELECT count(*) FROM pg_locks
                          WHERE locktype = 'advisory' AND pid = pg_backend_pid()) AS locks,
                        (SELECT count(*) FROM pg_cursors WHERE is_holdable) AS cursors,
                        (SELECT count(*) FROM orders) AS orders,
                        (SELECT count(*) FROM pg_listening_channels()) AS channels",
                json!([]),
            )
            .await
            .unwrap_or_else(|error| panic!("after {leaves}: {error}"));
        assert_eq!(
            clean["rows"][0],
            json!({
                "path": database.schema, "bound": "30s", "locks": 0, "cursors": 0, "orders": 0,
                "channels": 0
            }),
            "{leaves}"
        );
        let same = row.query(pid, json!([])).await.expect("reads");
        assert_eq!(first, same, "after {leaves}");
    }
}

#[tokio::test]
async fn many_nodes_share_the_pool() {
    let database = database!();
    let row = database
        .row_with(json!({}), json!({"max_size": 3}), AddressPolicy::Any)
        .await
        .expect("registers");

    let calls = (0..12).map(|number| {
        row.query(
            "SELECT $1::int AS number, pg_sleep(0.05)::text AS slept",
            json!([number]),
        )
    });
    let answers = futures::future::join_all(calls).await;

    for (number, answer) in answers.into_iter().enumerate() {
        assert_eq!(answer.expect("reads")["rows"][0]["number"], number);
    }
    assert!(row.connections().await <= 3);
}

#[tokio::test]
async fn a_long_statement_is_stopped_and_changed_nothing() {
    let database = database!();
    let row = database.row(json!({"statement_timeout_ms": 200})).await;

    let error = row
        .execute(
            "INSERT INTO orders SELECT 1, 'x', 1 FROM pg_sleep(30)",
            json!([]),
        )
        .await
        .expect_err("too long");

    assert!(detail(&error).contains("57014"), "{error}");
    assert!(error.is_retryable(), "it did nothing: {error}");
    assert_eq!(database.count("orders").await, 0);
}

#[rstest]
#[case::read(false)]
#[case::change(true)]
#[tokio::test]
async fn an_answer_has_a_limit(#[case] change: bool) {
    let database = database!();
    let row = database.row(json!({"max_result_bytes": 10_000})).await;
    let many = |count: u32| {
        if change {
            format!(
                "INSERT INTO orders SELECT n, 'x', 1 FROM generate_series(1, {count}) AS n \
                 RETURNING id"
            )
        } else {
            format!("SELECT n AS id FROM generate_series(1, {count}) AS n")
        }
    };
    let run = async |sql: String| {
        if change {
            row.execute(&sql, json!([])).await
        } else {
            row.query(&sql, json!([])).await
        }
    };

    let error = run(many(1_000_000)).await.expect_err("too large");
    assert!(detail(&error).contains("max_result_bytes"), "{error}");
    assert!(error.is_fatal(), "{error}");
    assert_eq!(database.count("orders").await, 0);

    let fits = run(many(500)).await.expect("fits, on a new connection");
    assert_eq!(fits["rows"].as_array().expect("rows").len(), 500);
}

/// The record of a change holds 1 MiB, whatever the resource allows.
#[tokio::test]
async fn a_change_returns_no_more_than_can_be_kept() {
    let database = database!();
    let row = database.row(json!({"max_result_bytes": 50_000_000})).await;
    let sql = "SELECT repeat('x', 1000000) AS it";

    row.query(sql, json!([])).await.expect("a read may");
    let error = row.execute(sql, json!([])).await.expect_err("too large");
    assert!(detail(&error).contains("1 MB"), "{error}");
}

/// `COPY` speaks a protocol of its own; the connection does not survive it.
#[rstest]
#[case::out("COPY orders TO STDOUT")]
#[case::back("COPY orders FROM STDIN")]
#[tokio::test]
async fn copy_is_refused_and_not_waited_for(#[case] sql: &str) {
    let database = database!();
    let row = database.row(json!({})).await;

    let error = tokio::time::timeout(Duration::from_secs(5), row.execute(sql, json!([])))
        .await
        .expect("does not hang")
        .expect_err("refused");
    assert!(detail(&error).contains("COPY"), "{error}");

    row.query("SELECT 1 AS a", json!([]))
        .await
        .expect("goes on");
}

/// The server dropped the idle connection: the next node does not notice.
#[tokio::test]
async fn a_connection_that_died_in_the_pool_is_replaced() {
    let database = database!();
    let row = database.row(json!({})).await;
    row.query("SELECT 1 AS a", json!([])).await.expect("reads");
    database.terminate(&row).await;
    tokio::time::sleep(Duration::from_millis(1_100)).await;

    row.query("SELECT 1 AS a", json!([])).await.expect("reads");
}

/// A connection that is lost while a statement runs did not commit anything.
#[tokio::test]
async fn a_connection_lost_before_the_commit_changed_nothing() {
    let database = database!();
    let row = database.row(json!({})).await;

    let (result, ()) = tokio::join!(
        row.execute(
            "INSERT INTO orders SELECT 1, 'x', 1 FROM pg_sleep(30)",
            json!([])
        ),
        async {
            database.until_active(&row).await;
            database.terminate(&row).await;
        }
    );

    let error = result.expect_err("lost");
    assert!(error.is_retryable(), "nothing was done: {error}");
    assert_eq!(database.count("orders").await, 0);
}

/// A call that has begun is finished and accounted for, also when nobody waits
/// for it any more. The next node gets a connection that is not in the middle
/// of it.
#[tokio::test]
async fn a_statement_that_began_is_finished() {
    let database = database!();
    let row = database.row(json!({})).await;

    let sql = "INSERT INTO orders SELECT 1, 'x', 1 FROM pg_sleep(1)";
    tokio::select! {
        result = row.execute(sql, json!([])) => panic!("ended first: {result:?}"),
        () = database.until_active(&row) => {},
    }

    let next = row
        .query("SELECT 1 AS a", json!([]))
        .await
        .expect("goes on");
    assert_eq!(next["rows"], json!([{"a": 1}]));
    assert_eq!(database.count("orders").await, 1);
}

/// A connection that is lost during the commit leaves the outcome open.
#[tokio::test]
async fn a_connection_lost_during_the_commit_is_not_repeated() {
    let database = database!();
    let row = database.row(json!({})).await;

    let (result, ()) = tokio::join!(
        // A deferred trigger that sleeps, so the backend is met in its COMMIT.
        row.execute("INSERT INTO slow_commits VALUES (1)", json!([])),
        async {
            database.until_active(&row).await;
            database.terminate(&row).await;
        }
    );

    let error = result.expect_err("lost");
    assert!(error.is_fatal(), "{error}");
    assert!(!error.is_retryable(), "{error}");
}

#[rstest]
#[case::password(json!({}), true, "refused the login")]
#[case::database(json!({"database": "nope"}), false, "3D000")]
#[case::host(json!({"host": "nope.invalid"}), false, "does not resolve")]
#[case::port(json!({"port": 1}), false, "server cannot be reached")]
#[tokio::test]
async fn a_row_that_cannot_connect_says_why(
    #[case] config: Value,
    #[case] wrong_password: bool,
    #[case] says: &str,
) {
    let mut database = database!();
    if wrong_password {
        database.password = "wrong-password".to_owned();
    }
    let row = database.row(config).await;

    let error = row.query("SELECT 1 AS a", json!([])).await.expect_err("no");

    let text = detail(&error);
    assert!(text.contains(says), "{text}");
    for quoted in ["nope", "wrong-password", "postgres\""] {
        assert!(!text.contains(quoted), "{text}");
    }
}

/// The server of the tests has an address of this machine.
#[tokio::test]
async fn a_private_network_is_closed_by_default() {
    let database = database!();
    let row: Row = database
        .row_with(json!({}), Value::Null, AddressPolicy::PublicOnly)
        .await
        .expect("registers");

    let error = row.query("SELECT 1 AS a", json!([])).await.expect_err("no");

    let text = detail(&error);
    assert!(text.contains("NEBULA_POSTGRES_PRIVATE_NETWORK"), "{text}");
    assert_eq!(row.connections().await, 0);
}

/// Whatever the server offers, a connection is never less protected than the
/// row says.
#[tokio::test]
async fn tls_is_never_given_up() {
    let database = database!();
    let encrypted = "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()";
    let certificate = database.certificate().await;

    let verified = database.row(json!({"tls": "verify"})).await;
    let error = verified.query(encrypted, json!([])).await.expect_err("no");
    assert!(
        detail(&error).contains("no encrypted connection"),
        "{error}"
    );
    assert!(error.is_fatal(), "{error}");

    let any = database.row(json!({"tls": "encrypt"})).await;
    let answer = any.query(encrypted, json!([])).await;
    let Some(certificate) = certificate else {
        let error = answer.expect_err("the server has no TLS");
        assert!(
            detail(&error).contains("no encrypted connection"),
            "{error}"
        );
        return;
    };
    assert_eq!(answer.expect("encrypts")["rows"][0]["ssl"], true);

    let trusting = database
        .row(json!({"tls": "verify", "extra_root_certificates_pem": [certificate]}))
        .await;
    let answer = trusting.query(encrypted, json!([])).await;
    assert_eq!(answer.expect("verifies")["rows"][0]["ssl"], true);
}
