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
        "CREATE TABLE s(a INTEGER, b INTEGER);
         INSERT INTO s VALUES (3, 30), (1, 10), (2, 20);",
    )
    .unwrap();
    same(
        &db,
        &[
            "SELECT a FROM s ORDER BY (count(*) OR 1) + 1",
            "SELECT a FROM s ORDER BY count(*) OR 1",
            "SELECT a FROM s ORDER BY (max(a) OR 1) + 1",
            "SELECT a FROM s ORDER BY max(a) OR 1",
            "SELECT a FROM s ORDER BY -(count(*) AND 0)",
            "SELECT a FROM s ORDER BY coalesce(count(*) OR 1, 0)",
            "SELECT count(*) FROM s ORDER BY (sum(a) OR 1) + 1",
            "SELECT a FROM s GROUP BY a ORDER BY (count(*) OR 1) + 1, a",
            "SELECT count(*) FROM s ORDER BY (count(*) OR 1) + count(*)",
            // In an aggregate query, a folded min/max in ORDER BY still picks the bare-column row.
            "SELECT b, min(a) FROM s ORDER BY max(a) OR 1",
            "SELECT b, min(a) FROM s ORDER BY (max(a) OR 1) + 1",
            "SELECT b, min(a) FROM s ORDER BY (max(a) AND 0) + 1",
            "SELECT b FROM s GROUP BY 1 ORDER BY (max(a) OR 1) + 1",
            "SELECT b, min(a) FROM s ORDER BY (sum(a) OR 1) + 1",
        ],
    );
    crate::differential::same_error(&db, "SELECT a FROM s HAVING (count(*) OR 1)");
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

    // 3. UPDATE OR IGNORE with a range on an indexed column visits in rowid order.
    let ign_db = dir.file("ign.db");
    std::fs::copy(&db_path, &ign_db).unwrap();
    let ref_ign = reference::query(
        &ign_db,
        "UPDATE OR IGNORE t SET f = 'z' WHERE e < 10; SELECT a, e, f FROM t ORDER BY a;",
    )
    .unwrap();
    assert_eq!(
        ref_ign,
        vec![
            vec![
                reference::Val::Int(1),
                reference::Val::Int(5),
                reference::Val::Text("x".into()),
            ],
            vec![
                reference::Val::Int(2),
                reference::Val::Int(3),
                reference::Val::Text("z".into()),
            ],
        ]
    );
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

    // 7. Later LEFT JOIN ON error with WHERE lookup on an intermediate table
    // now matches SQLite 3.54.1 (returns 0 instead of integer overflow).
    let out = db
        .query(
            "SELECT count(*) FROM z CROSS JOIN p LEFT JOIN p AS q ON abs(z.x) > 0 WHERE p.id = z.x",
        )
        .unwrap()
        .rows;
    assert_eq!(out, vec![vec![Value::Integer(0)]]);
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

#[test]
fn bool_constant_uses_rowid_and_index_lookup() {
    let dir = TempDir::new("rare-bool-lookup-317");
    let db_path = dir.file("bool_lookup.db");
    reference::exec(
        &db_path,
        "PRAGMA page_size = 4096;
         CREATE TABLE k(id INTEGER PRIMARY KEY, done INTEGER, b INTEGER, pad BLOB);
         CREATE INDEX k_db ON k(done, b);
         WITH RECURSIVE q(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM q WHERE i < 20000)
           INSERT INTO k SELECT i, CASE WHEN i IN (500, 1200, 1800) THEN 1 ELSE 0 END,
                               CASE i WHEN 500 THEN 9 WHEN 1200 THEN 3 ELSE 5 END,
                               zeroblob(200) FROM q;",
    )
    .unwrap();
    let mut db = Database::open(&db_path).unwrap();
    let scan_before = db.pages_read();
    db.query("SELECT count(*) FROM k").unwrap();
    let scan = db.pages_read() - scan_before;

    let mut cold = Database::open(&db_path).unwrap();
    let before = cold.pages_read();
    let res = cold.query("SELECT id FROM k WHERE done = TRUE").unwrap();
    let idx_reads = cold.pages_read() - before;
    assert_eq!(
        res.rows,
        vec![
            vec![Value::Integer(1200)],
            vec![Value::Integer(1800)],
            vec![Value::Integer(500)],
        ]
    );
    assert!(
        idx_reads * 10 < scan,
        "WHERE done = TRUE read {idx_reads} pages (scan {scan})"
    );

    let mut cold2 = Database::open(&db_path).unwrap();
    let before2 = cold2.pages_read();
    let res2 = cold2.query("SELECT id FROM k WHERE id = TRUE").unwrap();
    let rowid_reads = cold2.pages_read() - before2;
    assert_eq!(res2.rows, vec![vec![Value::Integer(1)]]);
    assert!(
        rowid_reads <= 5,
        "WHERE id = TRUE read {rowid_reads} pages, expected <= 5"
    );

    // Composite index order matches SQLite 3.54.1.
    let ord_db = dir.file("bool_order.db");
    reference::exec(
        &ord_db,
        "CREATE TABLE k(id INTEGER PRIMARY KEY, k INTEGER, b INTEGER);
         CREATE INDEX ki ON k(k, b);
         INSERT INTO k VALUES (1, 1, 9), (2, 1, 3), (3, 1, 5);
         CREATE TABLE f(done INTEGER, true INTEGER);
         CREATE INDEX fi ON f(done);
         INSERT INTO f VALUES (1, 2), (2, 2);",
    )
    .unwrap();
    same(
        &ord_db,
        &[
            "SELECT id FROM k WHERE k = TRUE",
            "SELECT done FROM f WHERE done = TRUE",
            "SELECT done FROM f WHERE done = +TRUE",
        ],
    );

    // UPDATE and DELETE with WHERE done = TRUE match the reference.
    let twins = crate::write::Twins::new(
        "rare-bool-write-317",
        "CREATE TABLE k(id INTEGER PRIMARY KEY, done INTEGER, b INTEGER);
         CREATE INDEX ki ON k(done, b);
         INSERT INTO k VALUES (1, 1, 9), (2, 1, 3), (3, 0, 5);",
    );
    assert!(twins.step("UPDATE k SET b = 99 WHERE done = TRUE"));
    assert!(twins.step("DELETE FROM k WHERE done = FALSE"));
    twins.compare(&["k"]);
}

#[test]
fn limit_offset_and_escape_accept_true_and_false() {
    let dir = TempDir::new("rare-bool-limit-escape-317");
    let db = dir.file("lim.db");
    reference::exec(
        &db,
        "CREATE TABLE s(a INTEGER);
         INSERT INTO s VALUES (3), (1), (2);
         CREATE TABLE f(true TEXT, c TEXT);
         INSERT INTO f VALUES ('!', 'x');",
    )
    .unwrap();
    same(
        &db,
        &[
            "SELECT a FROM s ORDER BY a LIMIT TRUE",
            "SELECT a FROM s ORDER BY a LIMIT FALSE",
            "SELECT a FROM s ORDER BY a LIMIT +TRUE",
            "SELECT a FROM s ORDER BY a LIMIT -TRUE",
            "SELECT a FROM s ORDER BY a LIMIT (TRUE)",
            "SELECT a FROM s ORDER BY a LIMIT -(TRUE)",
            "SELECT a FROM s ORDER BY a LIMIT -(-TRUE)",
            "SELECT a FROM s ORDER BY a LIMIT -(+(-TRUE))",
            "SELECT a FROM s ORDER BY a LIMIT -FALSE",
            "SELECT a FROM s ORDER BY a LIMIT ~FALSE",
            "SELECT a FROM s ORDER BY a LIMIT ~TRUE",
            "SELECT a FROM s ORDER BY a LIMIT 2 OFFSET TRUE",
            "SELECT a FROM s ORDER BY a LIMIT 2 OFFSET FALSE",
            "SELECT a FROM s ORDER BY a LIMIT 2 OFFSET +TRUE",
            "SELECT a FROM s ORDER BY a LIMIT 2 OFFSET -TRUE",
            "SELECT a FROM s ORDER BY a LIMIT 2 OFFSET -(FALSE)",
            "SELECT a FROM s ORDER BY a LIMIT 2 OFFSET ~FALSE",
            "SELECT a FROM s ORDER BY a LIMIT 2 OFFSET ~TRUE",
            "SELECT a FROM s ORDER BY a LIMIT 2 OFFSET - -TRUE",
            "SELECT a FROM s ORDER BY a LIMIT TRUE, -TRUE",
            "SELECT 'a' LIKE 'a' ESCAPE TRUE",
            "SELECT 'a' LIKE 'a' ESCAPE FALSE",
        ],
    );
    // When a real column named `true` exists, ESCAPE true is not a constant.
    let mut database = Database::open(&db).unwrap();
    let err = database
        .query("SELECT 1 FROM f WHERE 'a' LIKE 'a' ESCAPE true")
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("ESCAPE that is not a constant"),
        "unexpected: {err}"
    );
}

#[test]
fn aliases_named_true_and_false_win_over_constants() {
    let dir = TempDir::new("rare-bool-alias-317");
    let db = dir.file("alias.db");
    reference::exec(
        &db,
        "CREATE TABLE s(a INTEGER, b INTEGER);
         INSERT INTO s VALUES (3, 30), (1, 10), (2, 20);
         CREATE TABLE o(true INTEGER);
         INSERT INTO o VALUES (99);",
    )
    .unwrap();
    same(
        &db,
        &[
            "SELECT a AS \"true\" FROM s ORDER BY true",
            "SELECT a AS \"true\" FROM s ORDER BY +true",
            "SELECT a AS \"true\", count(*) FROM s GROUP BY true ORDER BY a",
            "SELECT a AS \"true\" FROM s UNION SELECT 5 ORDER BY true",
            "SELECT a AS \"true\" FROM s WHERE true = 3",
            "SELECT a AS \"true\" FROM s ORDER BY true + 0",
            "SELECT a AS \"true\" FROM s ORDER BY -true",
            "SELECT a AS \"true\", count(*) FROM s GROUP BY -true ORDER BY -true",
            "SELECT a AS \"false\" FROM s WHERE false = 2",
            "SELECT (SELECT a AS \"true\" FROM s WHERE true = 3) FROM o",
        ],
    );
}

#[test]
fn column_named_true_in_is_true_and_compound_order_by() {
    let dir = TempDir::new("rare-bool-is-true-317");
    let db = dir.file("is_true.db");
    reference::exec(
        &db,
        "CREATE TABLE f(true INTEGER, c TEXT);
         INSERT INTO f VALUES (10, 'x'), (0, 'y'), (NULL, 'z');
         CREATE TABLE s(a INTEGER);
         INSERT INTO s VALUES (1);
         CREATE TABLE o(true INTEGER);
         INSERT INTO o VALUES (10);",
    )
    .unwrap();
    same(
        &db,
        &[
            "SELECT c, true IS TRUE, 10 IS TRUE, 0 IS TRUE, NULL IS TRUE, 1 IS TRUE FROM f ORDER BY c",
            "SELECT c, 10 IS (TRUE), 0 IS true, 10 IS NOT TRUE FROM f ORDER BY c",
            "SELECT true FROM f UNION SELECT 5 ORDER BY true",
            "SELECT 10 AS \"true\", 10 IS TRUE FROM s LIMIT 1",
            "SELECT (SELECT 10 IS TRUE FROM s LIMIT 1) FROM o",
            "SELECT (SELECT 1 IS TRUE FROM s LIMIT 1) FROM o",
            "SELECT (SELECT 10 IS NOT TRUE FROM s LIMIT 1) FROM o",
        ],
    );
}

#[test]
fn derived_tables_do_not_shadow_true_and_false() {
    let dir = TempDir::new("rare-bool-derived-317");
    let db = dir.file("derived.db");
    reference::exec(
        &db,
        "CREATE TABLE f(true INTEGER, c TEXT);
         INSERT INTO f VALUES (10, 'x'), (0, 'y');
         CREATE TABLE s(a INTEGER);
         INSERT INTO s VALUES (1);
         CREATE VIEW v(true) AS SELECT 9;",
    )
    .unwrap();
    same(
        &db,
        &[
            "SELECT true FROM (SELECT 7 AS \"true\")",
            "WITH w(true) AS (SELECT 8) SELECT true FROM w",
            "SELECT true FROM v",
            "SELECT (SELECT true FROM s LIMIT 1) FROM (SELECT 7 AS \"true\")",
            "SELECT true FROM f JOIN (SELECT 7 AS \"true\") sub ON 1 ORDER BY f.c",
        ],
    );
}

#[test]
fn upsert_with_true_and_false_columns_prefers_target_table() {
    let twins = crate::write::Twins::new(
        "rare-bool-upsert-true-317",
        "CREATE TABLE u(id INTEGER PRIMARY KEY, true INTEGER, c INTEGER);
         INSERT INTO u VALUES (4, 1, 5);",
    );
    assert!(
        twins.step("INSERT INTO u VALUES (4, 2, 9) ON CONFLICT(id) DO UPDATE SET c = true + 100")
    );
    assert!(
        twins.step("INSERT INTO u VALUES (4, 2, 9) ON CONFLICT(id) DO UPDATE SET c = (1 IS TRUE)")
    );
    twins.compare(&["u"]);

    let twins_false = crate::write::Twins::new(
        "rare-bool-upsert-false-317",
        "CREATE TABLE uf(id INTEGER PRIMARY KEY, false INTEGER, c INTEGER);
         INSERT INTO uf VALUES (4, 0, 5);",
    );
    assert!(twins_false
        .step("INSERT INTO uf VALUES (4, 1, 9) ON CONFLICT(id) DO UPDATE SET c = 99 WHERE false"));
    assert!(twins_false.step(
        "INSERT INTO uf VALUES (4, 1, 9) ON CONFLICT(id) DO UPDATE SET c = 99 WHERE NOT false"
    ));
    twins_false.compare(&["uf"]);
}
