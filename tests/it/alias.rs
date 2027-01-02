//! Result column aliases in `WHERE`, `ON` and `ORDER BY` expressions,
//! operators after `IN (...)`, `BETWEEN` low bounds, and text literal aliases
//! against SQLite 3.54.1 (issue #313).

use crate::differential::same;
use crate::reference::{self, TempDir};
use rsqlite::Database;
use std::path::Path;

fn table_tree_depth(path: &Path, root_page: u32) -> u64 {
    let bytes = std::fs::read(path).unwrap();
    let raw_page_size = u16::from_be_bytes([bytes[16], bytes[17]]);
    let page_size = if raw_page_size == 1 {
        65536usize
    } else {
        usize::from(raw_page_size)
    };
    let mut page = root_page;
    let mut depth = 0u64;
    loop {
        depth += 1;
        let offset = (page as usize - 1) * page_size;
        let header_offset = if page == 1 { 100 } else { 0 };
        match bytes[offset + header_offset] {
            0x0d => return depth,
            0x05 => {
                page = u32::from_be_bytes([
                    bytes[offset + header_offset + 8],
                    bytes[offset + header_offset + 9],
                    bytes[offset + header_offset + 10],
                    bytes[offset + header_offset + 11],
                ]);
            }
            other => panic!("unexpected page type {other:#x} on page {page}"),
        }
    }
}

fn cold_reads(db_path: &Path, sql: &str) -> u64 {
    let mut db = Database::open(db_path).unwrap();
    let before = db.pages_read();
    db.query(sql).unwrap();
    db.pages_read() - before
}

#[test]
fn aliases_in_where_on_and_order_by_expressions_match_the_reference() {
    let dir = TempDir::new("alias-313");
    let db = dir.file("alias.db");
    reference::exec(
        &db,
        "CREATE TABLE t(a INTEGER, b INTEGER);
         INSERT INTO t VALUES (1, 10), (2, 20), (3, NULL), (NULL, 5);
         CREATE TABLE u(k INTEGER);
         INSERT INTO u VALUES (1), (1), (3);",
    )
    .unwrap();

    same(
        &db,
        &[
            // Result alias in WHERE.
            "SELECT a + 1 AS n FROM t WHERE n > 2 ORDER BY a",
            "SELECT a + 1 AS n FROM t WHERE n IN (2, 3) ORDER BY a",
            "SELECT a + 1 AS n FROM t WHERE n BETWEEN 2 AND 3 ORDER BY a",
            "SELECT a + 1 AS n FROM t WHERE CASE WHEN n > 2 THEN 1 ELSE 0 END ORDER BY a",
            "SELECT a + 1 AS n, b AS n FROM t WHERE n = 2",
            "SELECT a + 1 AS n FROM t WHERE (n + 1) > 3 ORDER BY a",
            "SELECT a + 1 AS n FROM t WHERE n IS NOT NULL ORDER BY a",
            "SELECT a + 1 AS n FROM t WHERE n LIKE '2'",
            "SELECT a + 1 AS n FROM t WHERE coalesce(n, 0) > 2 ORDER BY a",
            // Result alias in ON.
            "SELECT x.a + 1 AS n FROM t x JOIN t y ON y.a = n ORDER BY x.a",
            "SELECT x.a + 1 AS n, y.b FROM t x LEFT JOIN t y ON y.a = n ORDER BY x.a",
            // Column wins over alias.
            "SELECT b AS a FROM t WHERE a > 1 ORDER BY a",
            "SELECT b AS a FROM t ORDER BY -a",
            "SELECT b AS a FROM t ORDER BY a",
            // Result alias in ORDER BY expressions.
            "SELECT a + 1 AS n FROM t ORDER BY -n",
            "SELECT a + 1 AS n FROM t ORDER BY n + 0 DESC",
            "SELECT count(*) AS n FROM t ORDER BY -n",
            // Subqueries behind aliases.
            "SELECT (SELECT 7) AS n FROM t WHERE n = 7",
            "SELECT (SELECT a) AS n FROM t ORDER BY -n",
            "SELECT (SELECT count(*) FROM u WHERE u.k = t.a) AS n FROM t WHERE n > 0 ORDER BY t.a",
            // Alias with no column match in single-table WHERE.
            "SELECT a AS n FROM t WHERE n = 2",
            // Case-insensitive alias matching.
            "SELECT a + 1 AS N FROM t WHERE n > 2 ORDER BY -n",
        ],
    );

    // Aggregate behind an alias in WHERE or ON is a misuse error in both.
    let mut database = Database::open(&db).unwrap();
    for sql in [
        "SELECT count(*) AS n FROM t WHERE n > 0",
        "SELECT count(*) AS n FROM t x JOIN t y ON y.a = n",
    ] {
        let got = database.query(sql).unwrap_err().to_string();
        assert!(
            got.contains("misuse of aggregate"),
            "{sql}: unexpected rsqlite error: {got}"
        );
        let want = reference::exec(&db, sql).unwrap_err();
        assert!(
            want.contains("misuse of aggregate"),
            "{sql}: unexpected reference error: {want}"
        );
    }
}

#[test]
fn alias_as_join_key_preserves_index_order_and_short_circuits_errors() {
    let dir = TempDir::new("alias-join-313");
    let db = dir.file("join.db");
    reference::exec(
        &db,
        "CREATE TABLE a(x INTEGER);
         CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER, b INTEGER);
         CREATE INDEX i ON t(k, b);
         INSERT INTO a VALUES (4), (5);
         INSERT INTO t VALUES (1,5,30), (2,5,20), (3,6,9), (4,5,10), (5,6,1);",
    )
    .unwrap();
    same(
        &db,
        &[
            "SELECT a.x + 1 AS n, t.id FROM a CROSS JOIN t ON t.k = n",
            "SELECT a.x + 1 AS n, t.id FROM a LEFT JOIN t ON t.k = n",
            "SELECT a.x + 1 AS n, t.id FROM a CROSS JOIN t WHERE t.k = n LIMIT 1",
            "SELECT a.x + 1 AS n, t.id FROM a, t WHERE t.k = n LIMIT 1",
        ],
    );

    let err_dir = TempDir::new("alias-short-circuit-313");
    let err_db = err_dir.file("err.db");
    reference::exec(
        &err_db,
        "CREATE TABLE a(x INTEGER);
         INSERT INTO a VALUES (-9223372036854775808), (2);
         CREATE TABLE t(id INTEGER PRIMARY KEY);
         INSERT INTO t VALUES (2);",
    )
    .unwrap();
    same(
        &err_db,
        &[
            "SELECT abs(a.x) AS n, t.id FROM a CROSS JOIN t ON a.x > 0 AND t.id = n",
            "SELECT abs(x) AS n FROM a WHERE x > 0 AND n = 2",
        ],
    );
}

#[test]
fn alias_in_single_table_where_uses_rowid_and_index_lookup() {
    let dir = TempDir::new("alias-lookup-pages-313");
    let db_path = dir.file("large.db");
    reference::exec(
        &db_path,
        "PRAGMA page_size = 4096;
         CREATE TABLE p(id INTEGER PRIMARY KEY, k INTEGER, b BLOB);
         CREATE INDEX p_k ON p(k);
         WITH RECURSIVE q(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM q WHERE i < 20000)
           INSERT INTO p SELECT i, i, zeroblob(200) FROM q;",
    )
    .unwrap();
    let mut db = Database::open(&db_path).unwrap();
    let root_row = db
        .query("SELECT rootpage FROM sqlite_schema WHERE type = 'table' AND name = 'p'")
        .unwrap();
    let root_page = match root_row.rows[0][0] {
        rsqlite::Value::Integer(p) => p as u32,
        ref other => panic!("unexpected rootpage: {other:?}"),
    };
    let depth = table_tree_depth(&db_path, root_page);
    let scan = cold_reads(&db_path, "SELECT count(*) FROM p");

    let rowid_reads = cold_reads(&db_path, "SELECT id AS n, b FROM p WHERE n = 77");
    assert!(
        rowid_reads <= depth + 1,
        "alias rowid lookup read {rowid_reads} pages, expected <= {}",
        depth + 1
    );

    let index_reads = cold_reads(&db_path, "SELECT k AS n, id FROM p WHERE n = 77");
    assert!(
        index_reads * 10 < scan,
        "alias index lookup read {index_reads} pages (scan {scan})"
    );
}

#[test]
fn in_tail_between_low_bound_and_text_literal_alias_match_the_reference() {
    let dir = TempDir::new("alias-parser-313");
    let db = dir.file("parser.db");
    reference::exec(&db, "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1);").unwrap();

    same(
        &db,
        &[
            // Operators after IN (...).
            "SELECT 5 IN (1, 5) + 1",
            "SELECT 5 IN (1, 5) - 1",
            "SELECT 5 IN (1, 5) * 2",
            "SELECT 5 IN (1, 5) / 1",
            "SELECT 5 IN (1, 5) % 2",
            "SELECT 5 IN (1, 5) || 'x'",
            "SELECT 5 IN (1, 5) & 1",
            "SELECT 5 IN (1, 5) | 2",
            "SELECT 5 IN (1, 5) << 2",
            "SELECT 4 IN (4) << 2 >> 1",
            "SELECT 5 IN (1, 5) < 2",
            "SELECT 5 IN (1, 5) <= 1",
            "SELECT 5 IN (1, 5) > 0",
            "SELECT 5 IN (1, 5) >= 1",
            "SELECT 5 IN (1, 5) + 2 * 3",
            "SELECT 5 IN (1, 5) * 2 + 3",
            "SELECT 1 + 2 IN (2, 3) * 10",
            "SELECT 1 IN (1) + 1 IN (2)",
            "SELECT 1 IN (1) + 1 = 2",
            "SELECT 1 IN (1) + 2 || 'x'",
            "SELECT NOT 1 IN (1) + 1",
            "SELECT 1 NOT IN (1) + 1",
            "SELECT 1 IN () + 5",
            "SELECT 1 = 1 + 1",
            // BETWEEN low bound (and high bound precedence unchanged).
            "SELECT 3 BETWEEN 1 = 1 AND 5",
            "SELECT 3 BETWEEN 1 IN (1) AND 5",
            "SELECT 3 BETWEEN 1 IS 1 AND 5",
            "SELECT 3 BETWEEN 'a' LIKE 'a' AND 5",
            "SELECT 3 BETWEEN 1 ISNULL AND 5",
            "SELECT 3 BETWEEN 1 NOTNULL AND 5",
            "SELECT 3 BETWEEN 1 NOT NULL AND 5",
            "SELECT 3 BETWEEN 1 BETWEEN 0 AND 2 AND 5",
            "SELECT 3 NOT BETWEEN 1 = 1 AND 5",
            "SELECT 3 BETWEEN 1 AND 5 = 5",
            "SELECT 1 BETWEEN 1 AND 2 = 1",
            "SELECT 0 BETWEEN 0 AND 1 < 0",
            // Text literal as result column alias.
            "SELECT 1 'x'",
            "SELECT 1 AS 'x'",
            "SELECT 1 ''",
            "SELECT 1 'from'",
            "SELECT 1 'it''s'",
            "SELECT a 'col' FROM t",
        ],
    );

    // Check that the returned column name matches SQLite 3.54.1.
    let mut database = Database::open(&db).unwrap();
    for (sql, want_col) in [
        ("SELECT 1 'x'", "x"),
        ("SELECT 1 AS 'x'", "x"),
        ("SELECT 1 ''", ""),
        ("SELECT 1 'from'", "from"),
        ("SELECT 1 'it''s'", "it's"),
    ] {
        let result = database.query(sql).unwrap();
        assert_eq!(result.columns, vec![want_col], "{sql}");
    }
}

#[test]
fn depth_limits_hold_for_in_tail_and_nested_between() {
    let dir = TempDir::new("alias-depth-313");
    let mut db = Database::open(dir.file("depth.db")).unwrap();
    let in_chain = format!("SELECT 1 IN (1){}", " + 1".repeat(500));
    let err = db.query(&in_chain).unwrap_err();
    assert_eq!(
        err.to_string(),
        "Expression tree is too large (maximum depth 500)"
    );

    let in_in_chain = format!("SELECT 1 IN (1){}", " + 1 IN (1)".repeat(260));
    let err = db.query(&in_in_chain).unwrap_err();
    assert_eq!(
        err.to_string(),
        "Expression tree is too large (maximum depth 500)"
    );

    let nested_between = format!(
        "SELECT 1{}{}",
        " BETWEEN 1".repeat(110),
        " AND 2".repeat(110)
    );
    let err = db.query(&nested_between).unwrap_err();
    assert_eq!(err.to_string(), "Recursion limit");
}
