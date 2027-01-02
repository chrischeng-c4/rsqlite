//! Rare expressions corrected or documented as known differences against
//! SQLite 3.54.1 (issue #317).

use crate::differential::same;
use crate::reference::{self, TempDir};
use rsqlite::{Database, Value};

#[test]
fn isnull_and_notnull_before_operators_match_the_reference() {
    let dir = TempDir::new("rare-isnull-317");
    let db = dir.file("isnull.db");
    reference::exec(
        &db,
        "CREATE TABLE t(a INTEGER, b INTEGER);
         INSERT INTO t VALUES (1, 2), (NULL, 0), (5, 1), (0, -1);",
    )
    .unwrap();
    same(
        &db,
        &[
            "SELECT a, b, a ISNULL < b FROM t ORDER BY rowid",
            "SELECT a, b, a NOTNULL + 1 FROM t ORDER BY rowid",
            "SELECT a, b, a NOT NULL + 1 FROM t ORDER BY rowid",
            "SELECT a, a ISNULL + 2 * 3 FROM t ORDER BY rowid",
            "SELECT a, a ISNULL || 'x' FROM t ORDER BY rowid",
            "SELECT a, a NOTNULL * 5 FROM t ORDER BY rowid",
            "SELECT a, a ISNULL = 0 FROM t ORDER BY rowid",
            "SELECT a, a NOTNULL = 1 FROM t ORDER BY rowid",
            "SELECT NULL ISNULL + 1, NULL NOTNULL + 1",
            "SELECT a FROM t WHERE a NOTNULL + 1 = 2 ORDER BY rowid",
            "SELECT a FROM t ORDER BY a ISNULL < b DESC, rowid",
        ],
    );
}

#[test]
fn true_and_false_in_order_by_and_group_by_match_the_reference() {
    let dir = TempDir::new("rare-bool-pos-317");
    let db = dir.file("bool.db");
    reference::exec(
        &db,
        "CREATE TABLE s(a INTEGER, b INTEGER);
         INSERT INTO s VALUES (3, 30), (1, 10), (2, 20);",
    )
    .unwrap();
    same(
        &db,
        &[
            "SELECT a, b FROM s ORDER BY TRUE",
            "SELECT a, b FROM s ORDER BY FALSE",
            "SELECT a, b FROM s ORDER BY true",
            "SELECT a, b FROM s ORDER BY false",
            "SELECT count(*) FROM s GROUP BY TRUE",
            "SELECT count(*) FROM s GROUP BY FALSE",
            "SELECT count(*) FROM s GROUP BY true",
            "SELECT count(*) FROM s GROUP BY false",
        ],
    );
    crate::differential::same_error(&db, "SELECT a FROM s UNION SELECT a FROM s ORDER BY TRUE");
    crate::differential::same_error(&db, "SELECT a FROM s UNION SELECT a FROM s ORDER BY FALSE");
}

#[test]
fn columns_named_true_and_false_win_over_constants() {
    let dir = TempDir::new("rare-bool-col-317");
    let db = dir.file("col.db");
    reference::exec(
        &db,
        "CREATE TABLE t(true INTEGER, false INTEGER);
         INSERT INTO t VALUES (10, 20), (30, 40);
         CREATE TABLE s(a INTEGER);
         INSERT INTO s VALUES (1), (2);
         CREATE TABLE o(true INTEGER);
         INSERT INTO o VALUES (99);
         CREATE TABLE d(a DEFAULT true, b DEFAULT false);
         INSERT INTO d DEFAULT VALUES;",
    )
    .unwrap();
    same(
        &db,
        &[
            "SELECT true, false FROM t ORDER BY true",
            "SELECT t.true, t.false FROM t ORDER BY t.true",
            "SELECT true FROM t WHERE true = 10",
            "SELECT true + 1, -true FROM t ORDER BY true",
            "SELECT true FROM t ORDER BY true DESC",
            "SELECT count(*) FROM t GROUP BY true ORDER BY count(*)",
            "SELECT true IS TRUE FROM t ORDER BY true",
            "SELECT true, false FROM s LIMIT 1",
            "SELECT true + 1 FROM s LIMIT 1",
            "SELECT (SELECT true FROM s LIMIT 1) FROM o",
            "SELECT * FROM d",
            "SELECT \"true\" FROM t ORDER BY true",
        ],
    );
    crate::differential::same_error(&db, "SELECT [true] FROM s");
    crate::differential::same_error(&db, "SELECT s.true FROM s");
    crate::differential::same_error(&db, "SELECT true FROM t a JOIN t b ON 1");
}

#[test]
fn order_by_folded_aggregate_inside_expression_keeps_all_rows() {
    let dir = TempDir::new("rare-folded-agg-317");
    let db = dir.file("agg.db");
    reference::exec(
        &db,
        "CREATE TABLE s(a INTEGER);
         INSERT INTO s VALUES (3), (1), (2);",
    )
    .unwrap();
    same(
        &db,
        &[
            "SELECT a FROM s ORDER BY (count(*) OR 1) + 1",
            "SELECT a FROM s ORDER BY -(count(*) AND 0)",
            "SELECT a FROM s ORDER BY coalesce(count(*) OR 1, 0)",
            "SELECT count(*) FROM s ORDER BY (sum(a) OR 1) + 1",
            "SELECT a FROM s GROUP BY a ORDER BY (count(*) OR 1) + 1, a",
            "SELECT count(*) FROM s ORDER BY (count(*) OR 1) + count(*)",
        ],
    );
}

#[test]
fn known_differences_documented_in_readme_stay_as_described() {
    // 1. ORDER BY constant expressions that evaluate to 0 give rows instead of out-of-range error.
    let dir = TempDir::new("rare-known-317");
    let db_path = dir.file("known.db");
    reference::exec(
        &db_path,
        "CREATE TABLE s(a INTEGER);
         INSERT INTO s VALUES (1), (2);
         CREATE TABLE t(a INTEGER PRIMARY KEY, e INTEGER, f UNIQUE);
         CREATE INDEX ie ON t(e);
         INSERT INTO t VALUES (1, 5, 'x'), (2, 3, 'y');
         CREATE TABLE ac(a UNIQUE ON CONFLICT IGNORE, b UNIQUE ON CONFLICT REPLACE);
         INSERT INTO ac VALUES (1, 1), (2, 2);
         CREATE TABLE z(x INTEGER);
         INSERT INTO z VALUES (-9223372036854775808);
         CREATE TABLE p(id INTEGER PRIMARY KEY);
         INSERT INTO p VALUES (2);",
    )
    .unwrap();
    let mut db = Database::open(&db_path).unwrap();
    assert_eq!(
        db.query("SELECT a FROM s ORDER BY (1e0 IS NULL)")
            .unwrap()
            .rows,
        vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]
    );
    assert_eq!(
        db.query("SELECT a FROM s ORDER BY a AND 0").unwrap().rows,
        vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]
    );
    assert!(reference::exec(&db_path, "SELECT a FROM s ORDER BY (1e0 IS NULL)").is_err());

    // 2. WHERE 1 OR count(*) with GROUP BY gives misuse of aggregate.
    let err = db
        .query("SELECT a FROM s WHERE 1 OR count(*) GROUP BY a")
        .unwrap_err()
        .to_string();
    assert!(err.contains("misuse of aggregate"), "unexpected: {err}");

    // 3. UPDATE OR IGNORE / OR REPLACE with a range on an indexed column visits in rowid order.
    db.query("UPDATE OR IGNORE t SET f = 'z' WHERE e < 10")
        .unwrap();
    assert_eq!(
        db.query("SELECT a, e, f FROM t ORDER BY a").unwrap().rows,
        vec![
            vec![
                Value::Integer(1),
                Value::Integer(5),
                Value::Text("z".into())
            ],
            vec![
                Value::Integer(2),
                Value::Integer(3),
                Value::Text("y".into())
            ],
        ]
    );
    db.query("UPDATE OR REPLACE t SET f = 'w' WHERE e < 10")
        .unwrap();
    assert_eq!(
        db.query("SELECT a, e, f FROM t ORDER BY a").unwrap().rows,
        vec![vec![
            Value::Integer(2),
            Value::Integer(3),
            Value::Text("w".into())
        ]]
    );

    // 4. UNIQUE conflict message column order (ac.b in rsqlite, ac.a in SQLite).
    let err = db
        .query("INSERT OR ABORT INTO ac VALUES (1, 2)")
        .unwrap_err()
        .to_string();
    assert_eq!(err, "UNIQUE constraint failed: ac.b");
    let ref_err = reference::exec(&db_path, "INSERT OR ABORT INTO ac VALUES (1, 2)").unwrap_err();
    assert!(ref_err.contains("ac.a"), "unexpected reference: {ref_err}");

    // 5. Invalid UTF-8 text gives an error.
    let utf8_db = dir.file("bad_utf8.db");
    reference::exec(
        &utf8_db,
        "CREATE TABLE b(x TEXT); INSERT INTO b VALUES (CAST(x'ff' AS TEXT));",
    )
    .unwrap();
    let mut bad_utf8 = Database::open(&utf8_db).unwrap();
    let err = bad_utf8.query("SELECT x FROM b").unwrap_err().to_string();
    assert!(err.contains("text is not valid UTF-8"), "unexpected: {err}");

    // 6. A file cut inside its last page gives an error in rsqlite (SQLite reads zeros).
    let trunc_db = dir.file("trunc.db");
    reference::exec(
        &trunc_db,
        "CREATE TABLE b(x INTEGER); INSERT INTO b VALUES (1);",
    )
    .unwrap();
    let mut bytes = std::fs::read(&trunc_db).unwrap();
    bytes.pop();
    std::fs::write(&trunc_db, bytes).unwrap();
    assert!(reference::exec(&trunc_db, "SELECT * FROM b").is_ok());
    let mut trunc = Database::open(&trunc_db).unwrap();
    assert!(trunc.query("SELECT * FROM b").is_err());

    // 7. Later LEFT JOIN ON error with WHERE lookup on an intermediate table.
    let err = db
        .query(
            "SELECT count(*) FROM z CROSS JOIN p LEFT JOIN p AS q ON abs(z.x) > 0 WHERE p.id = z.x",
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("integer overflow"), "unexpected: {err}");
    let ref_out = reference::query(
        &db_path,
        "SELECT count(*) FROM z CROSS JOIN p LEFT JOIN p AS q ON abs(z.x) > 0 WHERE p.id = z.x",
    )
    .unwrap();
    assert_eq!(ref_out, vec![vec![reference::Val::Int(0)]]);
}

#[test]
fn name_resolution_edge_cases_match_docs() {
    let dir = TempDir::new("rare-names-doc-317");
    let db_path = dir.file("names.db");
    reference::exec(
        &db_path,
        "CREATE TABLE p(id INTEGER PRIMARY KEY, ref INTEGER);
         INSERT INTO p VALUES (1, 2), (2, 3), (3, 1);
         CREATE TABLE t(a INTEGER, b INTEGER);
         INSERT INTO t VALUES (1, 10), (2, 20);",
    )
    .unwrap();
    same(
        &db_path,
        &["SELECT ref AS rowid FROM p GROUP BY rowid ORDER BY id"],
    );
    crate::differential::same_error(&db_path, "SELECT a + 1 AS n, n FROM t");
    crate::differential::same_error(&db_path, "SELECT a + 1 AS n FROM t WHERE t.n > 1");

    // Outer result column alias inside a subquery is not supported.
    let mut db = Database::open(&db_path).unwrap();
    let err = db
        .query("SELECT a AS n FROM t WHERE (SELECT n) > 1")
        .unwrap_err()
        .to_string();
    assert!(err.contains("no such column: n"), "unexpected: {err}");
}
