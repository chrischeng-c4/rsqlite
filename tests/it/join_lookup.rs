//! Join inner-side rowid and index lookups: page counts and differential
//! tests against SQLite 3.54.1 (issue #316 step 2).

use crate::differential::same;
use crate::reference::{self, TempDir};
use crate::write::Twins;
use rsqlite::Database;
use std::path::Path;

/// The depth (number of pages on a root-to-leaf path) of the table B-tree at
/// `root_page` in the SQLite file `path`.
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

/// The number of page reads of one query on a freshly opened database.
fn cold_reads(db_path: &Path, sql: &str) -> u64 {
    let mut db = Database::open(db_path).unwrap();
    let before = db.pages_read();
    db.query(sql).unwrap();
    db.pages_read() - before
}

/// The root page number of table `name`.
fn root_page(db_path: &Path, name: &str) -> u32 {
    let mut db = Database::open(db_path).unwrap();
    let row = db
        .query(&format!(
            "SELECT rootpage FROM sqlite_schema WHERE type = 'table' AND name = '{name}'"
        ))
        .unwrap();
    match row.rows[0][0] {
        rsqlite::Value::Integer(p) => p as u32,
        ref other => panic!("unexpected rootpage: {other:?}"),
    }
}

/// The depth (number of pages on a root-to-leaf path) of the index B-tree at
/// `root_page` in the SQLite file `path`.
fn index_tree_depth(path: &Path, root_page: u32) -> u64 {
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
            0x0a => return depth,
            0x02 => {
                page = u32::from_be_bytes([
                    bytes[offset + header_offset + 8],
                    bytes[offset + header_offset + 9],
                    bytes[offset + header_offset + 10],
                    bytes[offset + header_offset + 11],
                ]);
            }
            other => panic!("unexpected index page type {other:#x} on page {page}"),
        }
    }
}

/// The root page number of index `name`.
fn index_root_page(db_path: &Path, name: &str) -> u32 {
    let mut db = Database::open(db_path).unwrap();
    let row = db
        .query(&format!(
            "SELECT rootpage FROM sqlite_schema WHERE type = 'index' AND name = '{name}'"
        ))
        .unwrap();
    match row.rows[0][0] {
        rsqlite::Value::Integer(p) => p as u32,
        ref other => panic!("unexpected index rootpage: {other:?}"),
    }
}

#[test]
fn join_inner_rowid_lookup_reads_at_most_tree_depth() {
    let dir = TempDir::new("join-lookup-pages");
    let db_path = dir.file("join20k.db");
    reference::exec(
        &db_path,
        "PRAGMA page_size = 4096;
         CREATE TABLE p(id INTEGER PRIMARY KEY, k INTEGER, b BLOB);
         CREATE INDEX p_k ON p(k);
         WITH RECURSIVE q(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM q WHERE i < 20001)
           INSERT INTO p SELECT i, i, zeroblob(200) FROM q WHERE i != 77;
         UPDATE p SET b = zeroblob(1048576) WHERE id = 78;
         CREATE TABLE o(x);
         INSERT INTO o VALUES (100);",
    )
    .unwrap();
    let p_depth = table_tree_depth(&db_path, root_page(&db_path, "p"));
    let outer_and_schema = cold_reads(&db_path, "SELECT count(*) FROM o");
    let max_reads = outer_and_schema + p_depth;

    for sql in [
        "SELECT p.id FROM o JOIN p ON p.id = o.x",
        "SELECT p.id FROM o, p WHERE p.id = o.x",
        "SELECT p.id FROM o CROSS JOIN p ON p.id = o.x",
        "SELECT p.id FROM o LEFT JOIN p ON p.id = o.x",
        "SELECT p.id FROM o JOIN p ON o.x = p.rowid",
        "SELECT p.id FROM o JOIN p ON p.k = o.x AND p.id = o.x",
    ] {
        let count = cold_reads(&db_path, sql);
        assert!(
            count <= max_reads,
            "{sql}: read {count} pages, expected <= {max_reads} (outer+schema {outer_and_schema} + depth {p_depth})"
        );
    }

    // Missing rowid 77 before row 78 (1 MiB blob): must not read overflow pages.
    reference::exec(&db_path, "DELETE FROM o; INSERT INTO o VALUES (77);").unwrap();
    let count = cold_reads(&db_path, "SELECT p.id FROM o JOIN p ON p.id = o.x");
    assert!(
        count <= max_reads,
        "missing rowid 77 read {count} pages, expected <= {max_reads}"
    );

    // Non-integer / NULL keys: must read no inner table pages.
    for val in ["NULL", "77.5", "'abc'", "x'3737'", "1e300"] {
        reference::exec(
            &db_path,
            &format!("DELETE FROM o; INSERT INTO o VALUES ({val});"),
        )
        .unwrap();
        let count = cold_reads(&db_path, "SELECT p.id FROM o LEFT JOIN p ON p.id = o.x");
        assert!(
            count <= outer_and_schema,
            "key {val}: read {count} pages, expected <= {outer_and_schema}"
        );
    }

    // Secondary index lookup on inner side reads far fewer pages than a full scan.
    let scan = cold_reads(&db_path, "SELECT count(*) FROM p");
    reference::exec(&db_path, "DELETE FROM o; INSERT INTO o VALUES (100);").unwrap();
    let idx_reads = cold_reads(&db_path, "SELECT p.id FROM o JOIN p ON p.k = o.x");
    assert!(
        idx_reads <= outer_and_schema + p_depth * 2,
        "index join read {idx_reads} pages (scan {scan}, depth {p_depth})"
    );

    // Correlated scalar subquery as lookup key reads at most tree depth.
    for sql in [
        "SELECT p.id FROM o JOIN p ON p.id = (SELECT o.x)",
        "SELECT p.id FROM o LEFT JOIN p ON p.id = (SELECT o.x)",
    ] {
        let count = cold_reads(&db_path, sql);
        assert!(
            count <= max_reads,
            "{sql}: read {count} pages, expected <= {max_reads}"
        );
    }
    reference::exec(&db_path, "DELETE FROM o; INSERT INTO o VALUES (77);").unwrap();
    let count = cold_reads(&db_path, "SELECT p.id FROM o JOIN p ON p.id = (SELECT o.x)");
    assert!(
        count <= max_reads,
        "missing rowid 77 via scalar subquery read {count} pages, expected <= {max_reads}"
    );
}

#[test]
fn join_composite_index_missing_key_reads_only_index_path() {
    let dir = TempDir::new("join-lookup-comp-missing");
    let db_path = dir.file("comp20k.db");
    reference::exec(
        &db_path,
        "PRAGMA page_size = 4096;
         CREATE TABLE p(id INTEGER PRIMARY KEY, k INTEGER, b TEXT);
         CREATE INDEX p_kb ON p(k, b);
         WITH RECURSIVE q(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM q WHERE i < 20001)
           INSERT INTO p SELECT i, i, printf('%020d', i) FROM q WHERE i != 77;
         CREATE TABLE o(x INTEGER);
         INSERT INTO o VALUES (77);",
    )
    .unwrap();
    let idx_depth = index_tree_depth(&db_path, index_root_page(&db_path, "p_kb"));
    let outer_and_schema = cold_reads(&db_path, "SELECT count(*) FROM o");
    let max_reads = outer_and_schema + idx_depth;
    for sql in [
        "SELECT p.id FROM o JOIN p ON p.k = o.x",
        "SELECT p.id FROM o LEFT JOIN p ON p.k = o.x",
        "SELECT p.id FROM o JOIN p ON p.k = (SELECT o.x)",
        "SELECT p.id FROM o LEFT JOIN p ON p.k = (SELECT o.x)",
    ] {
        let count = cold_reads(&db_path, sql);
        assert!(
            count <= max_reads,
            "{sql}: read {count} pages, expected <= {max_reads} (outer+schema {outer_and_schema} + index depth {idx_depth})"
        );
    }
}

#[test]
fn join_missing_rowid_at_leaf_end_does_not_read_sibling() {
    let dir = TempDir::new("join-lookup-leaf-end");
    let db_path = dir.file("leaf.db");
    {
        let mut db = Database::open(&db_path).unwrap();
        db.query(
            "CREATE TABLE p(id INTEGER PRIMARY KEY, b BLOB);
             INSERT INTO p WITH RECURSIVE q(i) AS
               (SELECT 1 UNION ALL SELECT i + 1 FROM q WHERE i < 20001)
               SELECT i, zeroblob(200) FROM q;
             DELETE FROM p WHERE id = 19;
             CREATE TABLE o(x);
             INSERT INTO o VALUES (19);",
        )
        .unwrap();
    }
    let p_depth = table_tree_depth(&db_path, root_page(&db_path, "p"));
    let outer_and_schema = cold_reads(&db_path, "SELECT count(*) FROM o");
    let max_reads = outer_and_schema + p_depth;
    let count = cold_reads(&db_path, "SELECT p.id FROM o LEFT JOIN p ON p.id = o.x");
    assert!(
        count <= max_reads,
        "missing rowid 19 at leaf end read {count} pages, expected <= {max_reads}"
    );
}

#[test]
fn join_kinds_types_aliases_and_affinities_match_the_reference() {
    let dir = TempDir::new("join-lookup-diff");
    let db = dir.file("diff.db");
    reference::exec(
        &db,
        "CREATE TABLE p(id INTEGER PRIMARY KEY, k INTEGER, txt TEXT, raw BLOB, label TEXT);
         CREATE INDEX p_k ON p(k);
         CREATE INDEX p_txt ON p(txt);
         CREATE INDEX p_raw ON p(raw);
         INSERT INTO p VALUES
           (-9223372036854775808, -1, '-1', x'01', 'min'),
           (0, 0, '0', x'30', 'zero'),
           (7, 7, '07', '7', 'seven'),
           (77, 77, '77', x'3737', 'seventy-seven'),
           (9007199254740992, 2, '2', x'02', 'two53'),
           (9007199254740993, 3, '3', x'03', 'two53plus1'),
           (9223372036854775807, 4, '4', x'04', 'max');
         CREATE TABLE o(id INTEGER PRIMARY KEY, ki INTEGER, kt TEXT, kv);
         INSERT INTO o VALUES
           (1, 77, '77', 77),
           (2, 77, '77.0', 77.0),
           (3, 7, '77.5', 77.5),
           (4, 999, 'abc', 'abc'),
           (5, NULL, NULL, NULL),
           (6, 0, '-0.0', -0.0),
           (7, 0, 'x', x'3737'),
           (8, 0, 'big', 1e300),
           (9, 0, 'max', 9223372036854775807),
           (10, 0, 'over', 9223372036854775808.0),
           (11, 0, 'min', -9223372036854775808),
           (12, 0, 'two53', 9007199254740992.0),
           (13, 0, 'two53p1', 9007199254740993),
           (14, 0, 'seven', 7);
         CREATE TABLE tr(rowid TEXT, label TEXT);
         CREATE INDEX tr_r ON tr(rowid);
         INSERT INTO tr VALUES ('77', 'text77'), ('1', 'text1');",
    )
    .unwrap();

    same(
        &db,
        &[
            // Inner, cross, comma, left, right, full joins with diverse key types.
            "SELECT o.id, p.id, p.label FROM o JOIN p ON p.id = o.kv ORDER BY o.id",
            "SELECT o.id, p.id, p.label FROM o JOIN p ON p.id = o.kt ORDER BY o.id",
            "SELECT o.id, p.id, p.label FROM o CROSS JOIN p ON p.id = o.kv ORDER BY o.id",
            "SELECT o.id, p.id, p.label FROM o, p WHERE p.id = o.kv ORDER BY o.id",
            "SELECT o.id, p.id, p.label FROM o LEFT JOIN p ON p.id = o.kv ORDER BY o.id",
            "SELECT o.id, p.id, p.label FROM o LEFT JOIN p ON p.id = o.kt ORDER BY o.id",
            "SELECT o.id, p.id, p.label FROM o LEFT JOIN p ON p.k = o.kv ORDER BY o.id",
            "SELECT o.id, p.id, p.label FROM o LEFT JOIN p ON p.k = o.kt ORDER BY o.id",
            "SELECT o.id, p.id, p.label FROM o RIGHT JOIN p ON p.id = o.kv ORDER BY o.id, p.id",
            "SELECT o.id, p.id, p.label FROM o FULL JOIN p ON p.id = o.kv ORDER BY o.id, p.id",
            // WHERE on a LEFT JOIN must not filter out NULL-padded rows before padding.
            "SELECT o.id, p.id FROM o LEFT JOIN p ON p.k = o.ki WHERE p.id IS NULL ORDER BY o.id",
            "SELECT o.id, p.id FROM o LEFT JOIN p ON p.k = o.ki WHERE p.id = 77 ORDER BY o.id",
            // Affinity mismatches and matches across indexed columns.
            "SELECT o.id, p.label FROM o JOIN p ON p.txt = o.ki ORDER BY o.id, p.id",
            "SELECT o.id, p.label FROM o JOIN p ON p.txt = o.kt ORDER BY o.id, p.id",
            "SELECT o.id, p.label FROM o JOIN p ON p.txt = o.ki + 0 ORDER BY o.id, p.id",
            "SELECT o.id, p.label FROM o JOIN p ON p.raw = o.ki ORDER BY o.id, p.id",
            "SELECT o.id, p.label FROM o JOIN p ON p.raw = o.kv ORDER BY o.id, p.id",
            "SELECT o.id, p.label FROM o JOIN p ON +p.k = o.kt ORDER BY o.id, p.id",
            "SELECT o.id, p.label FROM o JOIN p ON p.k = +o.kt ORDER BY o.id, p.id",
            // Self joins (same table name with different aliases).
            "SELECT a.id, b.id FROM p a JOIN p b ON b.id = a.k ORDER BY a.id",
            "SELECT a.id, b.id FROM p a LEFT JOIN p b ON b.id = a.k ORDER BY a.id",
            "SELECT a.id, b.id FROM p a JOIN p b ON b.k = a.id ORDER BY a.id",
            // Non-alias column literally named rowid on the inner side.
            "SELECT o.id, tr.label FROM o JOIN tr ON tr.rowid = o.kt ORDER BY o.id",
            "SELECT o.id, tr.label FROM o LEFT JOIN tr ON tr.rowid = o.ki ORDER BY o.id",
            // Two indexed equalities on the same inner table keep the first.
            "SELECT o.id, p.id FROM o JOIN p ON p.k = o.ki AND p.txt = o.kt ORDER BY o.id, p.id",
            // 3-way joins (including LEFT followed by INNER, and ON referencing right table).
            "SELECT a.id, b.id, c.id FROM o a JOIN p b ON b.id = a.ki JOIN p c ON c.id = b.k ORDER BY a.id",
            "SELECT a.id, b.id, c.id FROM o a LEFT JOIN p b ON b.id = a.ki JOIN p c ON c.id = b.k ORDER BY a.id",
            "SELECT a.id, b.id, c.id FROM o a JOIN p b ON b.id = c.k JOIN p c ON 1 WHERE c.id = a.ki ORDER BY a.id, b.id, c.id",
        ],
    );
}

#[test]
fn composite_index_join_matches_index_order_of_reference() {
    let setup = "CREATE TABLE a(x INTEGER);
        CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER, b INTEGER);
        CREATE INDEX i ON t(k, b);
        INSERT INTO a VALUES (5), (6);
        INSERT INTO t VALUES (1,5,30), (2,5,20), (3,6,9), (4,5,10), (5,6,1);";
    let dir = TempDir::new("join-lookup-composite");
    let db = dir.file("comp.db");
    reference::exec(&db, setup).unwrap();
    same(
        &db,
        &[
            "SELECT a.x, t.id FROM a CROSS JOIN t ON t.k = a.x",
            "SELECT a.x, t.id FROM a INNER JOIN t ON t.k = a.x",
            "SELECT a.x, t.id FROM a LEFT JOIN t ON t.k = a.x",
            "SELECT a.x, t.id FROM a, t WHERE t.k = a.x",
            "SELECT a.x, t.id FROM a CROSS JOIN t ON t.k = a.x LIMIT 1",
            "SELECT a.x, t.id FROM a INNER JOIN t ON t.k = a.x LIMIT 1",
            "SELECT a.x, t.id FROM a LEFT JOIN t ON t.k = a.x LIMIT 1",
        ],
    );

    // Trigger body and INSERT ... SELECT use the same index order.
    let trig_setup = "CREATE TABLE a(x INTEGER);
        CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER, b INTEGER);
        CREATE INDEX i ON t(k, b);
        INSERT INTO a VALUES (5), (6);
        INSERT INTO t VALUES (1,5,30), (2,5,20), (3,6,9), (4,5,10), (5,6,1);
        CREATE TABLE ins_log(x INTEGER, tid INTEGER);
        CREATE TABLE trig_log(x INTEGER, tid INTEGER);
        CREATE TABLE s(v INTEGER);
        CREATE TRIGGER s_after AFTER INSERT ON s BEGIN
          INSERT INTO trig_log SELECT a.x, t.id FROM a CROSS JOIN t ON t.k = a.x;
        END;";
    let twins = Twins::new("join-lookup-comp-trig-ins", trig_setup);
    assert!(twins.step("INSERT INTO ins_log SELECT a.x, t.id FROM a INNER JOIN t ON t.k = a.x"));
    assert!(twins.step("INSERT INTO s VALUES (1)"));
    twins.compare(&["ins_log", "trig_log"]);
}

#[test]
fn join_with_correlated_subqueries_matches_the_reference() {
    let dir = TempDir::new("join-lookup-subq");
    let db = dir.file("subq.db");
    reference::exec(
        &db,
        "CREATE TABLE a(id INTEGER PRIMARY KEY, x INTEGER);
         CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER, b INTEGER);
         CREATE INDEX t_k ON t(k);
         CREATE TABLE q(v INTEGER);
         INSERT INTO a VALUES (1, 2), (2, 3), (3, 99), (4, NULL);
         INSERT INTO t VALUES (1, 2, 10), (2, 2, 20), (3, 3, 30);
         INSERT INTO q VALUES (10), (10), (30);",
    )
    .unwrap();
    same(
        &db,
        &[
            "SELECT a.id, t.id, (SELECT count(*) FROM q WHERE q.v = t.b) FROM a JOIN t ON t.id = a.x AND EXISTS (SELECT 1 FROM q WHERE q.v = t.b) ORDER BY a.id, t.id",
            "SELECT a.id, t.id, (SELECT count(*) FROM q WHERE q.v = t.b) FROM a LEFT JOIN t ON t.k = a.x AND (SELECT count(*) FROM q WHERE q.v = t.b) > 0 ORDER BY a.id, t.id",
            "SELECT a.id, t.id FROM a JOIN t ON t.id = (SELECT a.x) ORDER BY a.id, t.id",
        ],
    );

    // Correlated scalar subquery as lookup key must preserve composite index order.
    let comp_setup = "CREATE TABLE a(x INTEGER);
        CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER, b INTEGER);
        CREATE INDEX i ON t(k, b);
        INSERT INTO a VALUES (5), (6);
        INSERT INTO t VALUES (1,5,30), (2,5,20), (3,6,9), (4,5,10), (5,6,1);
        CREATE TABLE ins_log(x INTEGER, tid INTEGER);";
    let comp_dir = TempDir::new("join-lookup-subq-comp");
    let comp_db = comp_dir.file("comp.db");
    reference::exec(&comp_db, comp_setup).unwrap();
    same(
        &comp_db,
        &[
            "SELECT a.x, t.id FROM a CROSS JOIN t ON t.k = (SELECT a.x) LIMIT 1",
            "SELECT a.x, t.id FROM a CROSS JOIN t ON t.k = (SELECT a.x)",
            "SELECT a.x, t.id FROM a INNER JOIN t ON t.k = (SELECT a.x) LIMIT 1",
            "SELECT a.x, t.id FROM a LEFT JOIN t ON t.k = (SELECT a.x) LIMIT 1",
            "SELECT a.x, t.id FROM a CROSS JOIN t ON t.k = (SELECT t.k) ORDER BY a.x, t.id",
        ],
    );
    let twins = Twins::new("join-lookup-subq-ins", comp_setup);
    assert!(twins
        .step("INSERT INTO ins_log SELECT a.x, t.id FROM a CROSS JOIN t ON t.k = (SELECT a.x)"));
    twins.compare(&["ins_log"]);

    // Safe scalar expressions (coalesce, LIMIT 1 in scalar subquery) keep index order.
    same(
        &comp_db,
        &[
            "SELECT t.id FROM a CROSS JOIN t ON t.k = coalesce(a.x, 0) LIMIT 1",
            "SELECT t.id FROM a CROSS JOIN t ON t.k = (SELECT a.x LIMIT 1) LIMIT 1",
            "SELECT t.id FROM a CROSS JOIN t ON t.k = (SELECT coalesce(a.x, 0) LIMIT 1) LIMIT 1",
        ],
    );
    let expr_twins = Twins::new("join-lookup-coalesce-ins", comp_setup);
    assert!(expr_twins.step(
        "INSERT INTO ins_log SELECT a.x, t.id FROM a CROSS JOIN t ON t.k = coalesce(a.x, 0)"
    ));
    expr_twins.compare(&["ins_log"]);
}

#[test]
fn join_keeps_earlier_raise_and_errors_when_key_missing() {
    let setup = "CREATE TABLE a(x INTEGER);
        INSERT INTO a VALUES (-1);
        CREATE TABLE p(id INTEGER PRIMARY KEY);
        INSERT INTO p VALUES (2);
        CREATE TABLE log(v);
        CREATE TRIGGER g BEFORE INSERT ON log BEGIN
          SELECT 1 FROM a JOIN p ON (a.x > 0 OR RAISE(ABORT, 'bad key')) AND p.id = a.x;
        END;";
    let twins = Twins::new("join-lookup-raise-on", setup);
    assert!(!twins.step("INSERT INTO log VALUES (77)"));
    twins.compare(&["log"]);

    let comma_setup = "CREATE TABLE a(x INTEGER);
        INSERT INTO a VALUES (-1);
        CREATE TABLE p(id INTEGER PRIMARY KEY);
        INSERT INTO p VALUES (2);
        CREATE TABLE log(v);
        CREATE TRIGGER g BEFORE INSERT ON log BEGIN
          SELECT 1 FROM a, p WHERE (a.x > 0 OR RAISE(ABORT, 'bad key')) AND p.id = a.x;
        END;";
    let comma_twins = Twins::new("join-lookup-raise-where", comma_setup);
    assert!(!comma_twins.step("INSERT INTO log VALUES (77)"));
    comma_twins.compare(&["log"]);

    let dir = TempDir::new("join-lookup-where-overflow");
    let db = dir.file("ovf.db");
    reference::exec(
        &db,
        "CREATE TABLE a(x INTEGER);
         INSERT INTO a VALUES (-9223372036854775808);
         CREATE TABLE p(id INTEGER PRIMARY KEY);
         INSERT INTO p VALUES (2);",
    )
    .unwrap();
    crate::differential::same_error(
        &db,
        "SELECT count(*) FROM a, p WHERE abs(a.x) > 0 AND p.id = a.x",
    );
}

#[test]
fn join_on_utf16_text_index_matches_the_reference() {
    for (name, encoding) in [("utf16le", "UTF-16le"), ("utf16be", "UTF-16be")] {
        let dir = TempDir::new(&format!("join-lookup-{name}"));
        let db = dir.file("u16.db");
        reference::exec(
            &db,
            &format!(
                "PRAGMA encoding = '{encoding}';
                 CREATE TABLE a(x TEXT);
                 INSERT INTO a VALUES ('A');
                 CREATE TABLE p(k TEXT);
                 CREATE INDEX i ON p(k);
                 INSERT INTO p VALUES ('A');"
            ),
        )
        .unwrap();
        same(
            &db,
            &[
                "SELECT a.x, p.k FROM a CROSS JOIN p ON p.k = a.x",
                "SELECT a.x, p.k FROM a INNER JOIN p ON p.k = a.x",
                "SELECT a.x, p.k FROM a LEFT JOIN p ON p.k = a.x",
            ],
        );
    }
}

#[test]
fn join_composite_index_missing_key_skips_next_row_overflow() {
    let dir = TempDir::new("join-lookup-comp-overflow");
    let db_path = dir.file("comp_ovf.db");
    reference::exec(
        &db_path,
        "PRAGMA page_size = 4096;
         CREATE TABLE p(id INTEGER PRIMARY KEY, k INTEGER, b BLOB);
         CREATE INDEX p_kb ON p(k, b);
         INSERT INTO p VALUES (1, 78, zeroblob(1048576));
         CREATE TABLE o(x INTEGER);
         INSERT INTO o VALUES (77);",
    )
    .unwrap();
    let idx_depth = index_tree_depth(&db_path, index_root_page(&db_path, "p_kb"));
    let outer_and_schema = cold_reads(&db_path, "SELECT count(*) FROM o");
    let max_reads = outer_and_schema + idx_depth;
    for sql in [
        "SELECT p.id FROM o JOIN p ON p.k = o.x",
        "SELECT p.id FROM o LEFT JOIN p ON p.k = o.x",
        "SELECT p.id FROM o JOIN p ON p.k = (SELECT o.x)",
    ] {
        let count = cold_reads(&db_path, sql);
        assert!(
            count <= max_reads,
            "{sql}: read {count} pages, expected <= {max_reads} (outer+schema {outer_and_schema} + index depth {idx_depth})"
        );
    }
}

#[test]
fn join_short_circuits_before_fallible_key_expression() {
    let dir = TempDir::new("join-lookup-fallible-key");
    let db = dir.file("fallible.db");
    reference::exec(
        &db,
        "CREATE TABLE a(x INTEGER);
         CREATE TABLE p(id INTEGER PRIMARY KEY, k INTEGER);
         CREATE INDEX p_k ON p(k);
         INSERT INTO a VALUES (-9223372036854775808), (2);
         INSERT INTO p VALUES (2, 2);",
    )
    .unwrap();
    same(
        &db,
        &[
            "SELECT a.x, p.id FROM a JOIN p ON a.x > 0 AND p.id = abs(a.x) ORDER BY a.x",
            "SELECT a.x, p.id FROM a, p WHERE a.x > 0 AND p.id = abs(a.x) ORDER BY a.x",
            "SELECT a.x, p.id FROM a JOIN p ON a.x > 0 AND p.k = abs(a.x) ORDER BY a.x",
            "SELECT a.x, p.id FROM a JOIN p ON a.x > 0 AND p.id = (SELECT abs(a.x)) ORDER BY a.x",
            "SELECT a.x, p.id FROM a JOIN p ON a.x > 0 AND p.id = coalesce(a.x, abs(a.x)) ORDER BY a.x",
        ],
    );
    // Keep pre-PR short-circuit behavior for LEFT JOIN too (no overflow).
    let mut database = Database::open(&db).unwrap();
    let rows = database
        .query("SELECT a.x, p.id FROM a LEFT JOIN p ON a.x > 0 AND p.id = abs(a.x) ORDER BY a.x")
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        vec![
            vec![
                rsqlite::Value::Integer(-9_223_372_036_854_775_808),
                rsqlite::Value::Null
            ],
            vec![rsqlite::Value::Integer(2), rsqlite::Value::Integer(2)],
        ]
    );
}

#[test]
fn join_where_lookup_does_not_skip_later_on_error() {
    let cases = [
        (
            "later-cross-rowid",
            "SELECT 1 FROM a CROSS JOIN p CROSS JOIN p AS q \
             ON (a.x > 0 OR RAISE(ABORT, 'bad key')) WHERE p.id = a.x;",
        ),
        (
            "later-cross-index",
            "SELECT 1 FROM a CROSS JOIN p CROSS JOIN p AS q \
             ON (a.x > 0 OR RAISE(ABORT, 'bad key')) WHERE p.k = a.x;",
        ),
        (
            "later-four-source",
            "SELECT 1 FROM a CROSS JOIN p CROSS JOIN p AS m CROSS JOIN p AS q \
             ON (a.x > 0 OR RAISE(ABORT, 'bad key')) WHERE p.id = a.x;",
        ),
    ];
    for (name, body) in cases {
        let setup = format!(
            "CREATE TABLE a(x INTEGER);
             INSERT INTO a VALUES (-1);
             CREATE TABLE p(id INTEGER PRIMARY KEY, k INTEGER);
             CREATE INDEX p_k ON p(k);
             INSERT INTO p VALUES (2, 2);
             CREATE TABLE log(v);
             CREATE TRIGGER g BEFORE INSERT ON log BEGIN
               {body}
             END;"
        );
        let twins = Twins::new(&format!("join-lookup-{name}"), &setup);
        assert!(!twins.step("INSERT INTO log VALUES (77)"), "{name}");
        twins.compare(&["log"]);
    }

    // For a later LEFT JOIN whose ON raises, SQLite 3.54.1 skips the ON after
    // narrowing p via WHERE, but base rsqlite aborts; keep the conservative
    // fallback to scan so the earlier rsqlite behavior does not change.
    let left_dir = TempDir::new("join-lookup-later-left-rowid");
    let left_db_path = left_dir.file("left.db");
    let mut left_db = Database::open(&left_db_path).unwrap();
    left_db
        .query(
            "CREATE TABLE a(x INTEGER);
             INSERT INTO a VALUES (-1);
             CREATE TABLE p(id INTEGER PRIMARY KEY, k INTEGER);
             CREATE INDEX p_k ON p(k);
             INSERT INTO p VALUES (2, 2);
             CREATE TABLE log(v);
             CREATE TRIGGER g BEFORE INSERT ON log BEGIN
               SELECT 1 FROM a CROSS JOIN p LEFT JOIN p AS q
                 ON (a.x > 0 OR RAISE(ABORT, 'bad key')) WHERE p.id = a.x;
             END;",
        )
        .unwrap();
    let err = left_db.query("INSERT INTO log VALUES (77)").unwrap_err();
    assert!(
        err.to_string().contains("bad key"),
        "unexpected error: {err}"
    );
    assert!(left_db.query("SELECT * FROM log").unwrap().rows.is_empty());

    let dir = TempDir::new("join-lookup-later-on-overflow");
    let db = dir.file("ovf.db");
    reference::exec(
        &db,
        "CREATE TABLE a(x INTEGER);
         INSERT INTO a VALUES (-9223372036854775808);
         CREATE TABLE p(id INTEGER PRIMARY KEY, k INTEGER);
         CREATE INDEX p_k ON p(k);
         INSERT INTO p VALUES (2, 2);",
    )
    .unwrap();
    for sql in [
        "SELECT count(*) FROM a CROSS JOIN p CROSS JOIN p AS q ON abs(a.x) > 0 WHERE p.id = a.x",
        "SELECT count(*) FROM a CROSS JOIN p CROSS JOIN p AS q ON abs(a.x) > 0 WHERE p.k = a.x",
        "SELECT count(*) FROM a CROSS JOIN p CROSS JOIN p AS q ON (SELECT abs(a.x)) > 0 WHERE p.id = a.x",
        "SELECT count(*) FROM a CROSS JOIN p ON (SELECT abs(a.x)) > 0 AND p.id = a.x",
        "SELECT count(*) FROM a, p WHERE (SELECT abs(a.x)) > 0 AND p.id = a.x",
    ] {
        crate::differential::same_error(&db, sql);
    }
    let mut ovf_db = Database::open(&db).unwrap();
    let err = ovf_db
        .query(
            "SELECT count(*) FROM a CROSS JOIN p LEFT JOIN p AS q ON abs(a.x) > 0 WHERE p.id = a.x",
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("integer overflow"),
        "unexpected error: {err}"
    );

    // A later ON term that is safe (including a safe scalar subquery) still
    // allows the WHERE lookup on the intermediate source.
    let page_dir = TempDir::new("join-lookup-later-safe-pages");
    let db_path = page_dir.file("safe20k.db");
    reference::exec(
        &db_path,
        "PRAGMA page_size = 4096;
         CREATE TABLE p(id INTEGER PRIMARY KEY, b BLOB);
         WITH RECURSIVE q(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM q WHERE i < 20001)
           INSERT INTO p SELECT i, zeroblob(200) FROM q;
         CREATE TABLE o(x INTEGER);
         INSERT INTO o VALUES (100);",
    )
    .unwrap();
    let p_depth = table_tree_depth(&db_path, root_page(&db_path, "p"));
    let base = cold_reads(&db_path, "SELECT count(*) FROM o CROSS JOIN o AS q");
    let count = cold_reads(
        &db_path,
        "SELECT p.id FROM o CROSS JOIN p CROSS JOIN o AS q ON (SELECT o.x) > 0 WHERE p.id = o.x",
    );
    assert!(
        count <= base + p_depth,
        "safe 3-source WHERE lookup read {count} pages, expected <= {} (base {base} + depth {p_depth})",
        base + p_depth
    );
}

#[test]
fn join_safe_scalar_subquery_before_key_keeps_index_order() {
    let setup = "CREATE TABLE a(x INTEGER);
        CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER, b INTEGER);
        CREATE INDEX i ON t(k, b);
        INSERT INTO a VALUES (5), (6);
        INSERT INTO t VALUES (1,5,30), (2,5,20), (3,6,9), (4,5,10), (5,6,1);
        CREATE TABLE ins_log(x INTEGER, tid INTEGER);";
    let dir = TempDir::new("join-lookup-subq-before-key");
    let db = dir.file("comp.db");
    reference::exec(&db, setup).unwrap();
    same(
        &db,
        &[
            "SELECT t.id FROM a CROSS JOIN t ON (SELECT a.x) > 0 AND t.k = a.x LIMIT 1",
            "SELECT t.id FROM a INNER JOIN t ON (SELECT a.x) > 0 AND t.k = a.x LIMIT 1",
            "SELECT t.id FROM a LEFT JOIN t ON (SELECT a.x) > 0 AND t.k = a.x LIMIT 1",
            "SELECT t.id FROM a, t WHERE (SELECT a.x) > 0 AND t.k = a.x LIMIT 1",
            "SELECT t.id FROM a CROSS JOIN t ON (SELECT coalesce(a.x, 0) LIMIT 1) > 0 AND t.k = a.x LIMIT 1",
            "SELECT t.id FROM a CROSS JOIN t ON (SELECT t.k) > 0 AND t.k = a.x LIMIT 1",
            "SELECT t.id FROM a CROSS JOIN t CROSS JOIN a AS q ON (SELECT a.x) > 0 WHERE (SELECT a.x) > 0 AND t.k = a.x LIMIT 1",
        ],
    );
    let twins = Twins::new("join-lookup-subq-before-ins", setup);
    assert!(twins.step(
        "INSERT INTO ins_log SELECT a.x, t.id FROM a CROSS JOIN t ON (SELECT a.x) > 0 AND t.k = a.x"
    ));
    twins.compare(&["ins_log"]);
}

#[test]
fn outer_filter_skips_or_reads_inner_table_once_on_20000_rows() {
    let dir = TempDir::new("join-place-pages-362");
    let db_path = dir.file("p20k.db");
    reference::exec(
        &db_path,
        "PRAGMA page_size = 4096;
         CREATE TABLE p(id INTEGER PRIMARY KEY, v INTEGER, b BLOB);
         WITH RECURSIVE q(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM q WHERE i < 20000)
           INSERT INTO p SELECT i, i, zeroblob(200) FROM q;
         CREATE TABLE c(id INTEGER PRIMARY KEY, p INTEGER, s TEXT);
         WITH RECURSIVE q(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM q WHERE i < 200)
           INSERT INTO c SELECT i, i, CASE WHEN i IN (5, 10) THEN 'open' ELSE 'closed' END FROM q;",
    )
    .unwrap();
    let outer_and_schema = cold_reads(&db_path, "SELECT count(*) FROM c");
    let p_full_scan = cold_reads(&db_path, "SELECT count(*) FROM p");
    assert!(
        p_full_scan > 50,
        "expected p to span many pages, got {p_full_scan}"
    );

    // c.s = 'none' matches no outer row, so p's B-tree must not be read at all.
    for sql in [
        "SELECT count(*) FROM c CROSS JOIN p WHERE c.s = 'none'",
        "SELECT count(*) FROM c CROSS JOIN p WHERE c.s = 'none' AND p.id = c.p",
    ] {
        let count = cold_reads(&db_path, sql);
        assert!(
            count <= outer_and_schema,
            "{sql}: read {count} pages, expected <= {outer_and_schema} (p scan {p_full_scan})"
        );
    }

    // c.id = 5 with no lookup on p reads p's B-tree exactly once.
    let one_pass = cold_reads(
        &db_path,
        "SELECT count(*) FROM c CROSS JOIN p WHERE c.id = 5",
    );
    // Two matching outer rows (s = 'open') must also read p's B-tree only once.
    let two_pass = cold_reads(
        &db_path,
        "SELECT count(*) FROM c CROSS JOIN p WHERE c.s = 'open'",
    );
    assert_eq!(
        one_pass, two_pass,
        "p should be read once regardless of outer match count"
    );
    assert!(
        one_pass <= outer_and_schema + p_full_scan,
        "c.id = 5 read {one_pass} pages, expected <= {} (outer {outer_and_schema} + p {p_full_scan})",
        outer_and_schema + p_full_scan
    );
}

#[test]
fn join_condition_placement_rules_match_the_reference() {
    let dir = TempDir::new("join-place-rules-362");
    let db = dir.file("rules.db");
    reference::exec(
        &db,
        "CREATE TABLE a(id INTEGER PRIMARY KEY, k INTEGER, v INTEGER);
         CREATE TABLE b(id INTEGER PRIMARY KEY, k INTEGER, x INTEGER, v INTEGER);
         CREATE TABLE c(id INTEGER PRIMARY KEY, k INTEGER, x INTEGER);
         INSERT INTO a VALUES (1, 1, 1), (2, 2, -9223372036854775808), (3, 3, 2);
         INSERT INTO b VALUES (1, 1, 5, 5), (2, 1, NULL, 1);
         INSERT INTO c VALUES (1, 1, 10), (2, 2, 20);",
    )
    .unwrap();
    same(
        &db,
        &[
            // Rule 1: inner/cross ON referencing an earlier table runs before the next table.
            "SELECT a.id, b.id FROM a CROSS JOIN b ON b.k = a.k AND a.id = 1 ORDER BY a.id, b.id",
            "SELECT a.id, b.id, c.id FROM a CROSS JOIN b CROSS JOIN c ON a.id = 1 AND b.k = a.k AND c.k = a.k ORDER BY a.id, b.id, c.id",
            // Rule 3: LEFT JOIN ON stays at that table even when it reads only earlier tables.
            "SELECT a.id, b.id FROM a LEFT JOIN b ON a.id = 1 ORDER BY a.id, b.id",
            "SELECT a.id, b.id FROM a LEFT JOIN b ON a.id = 99 ORDER BY a.id, b.id",
            // Rule 4: post-LEFT-JOIN conditions run after NULL padding (example of issue #362).
            "SELECT a.id, b.x FROM a LEFT JOIN b ON b.k = a.k JOIN c ON b.x IS NULL ORDER BY a.id, c.id",
            "SELECT a.id, b.x FROM a LEFT JOIN b ON b.k = a.k CROSS JOIN c ON b.x IS NULL ORDER BY a.id, c.id",
            "SELECT a.id, b.x FROM a LEFT JOIN b ON b.k = a.k WHERE b.x IS NULL ORDER BY a.id",
            "SELECT a.id, b.x, c.id FROM a LEFT JOIN b ON b.k = a.k LEFT JOIN c ON c.k = a.k WHERE b.x IS NULL ORDER BY a.id, c.id",
            // Rule 4 with two LEFT JOINs.
            "SELECT a.id, b.id, c.id FROM a LEFT JOIN b ON b.k = a.k LEFT JOIN c ON b.x IS NULL AND c.k = a.k ORDER BY a.id, b.id, c.id",
            // Rule 4: b has both a matching non-NULL row (1,5) and a matching NULL row (1,NULL).
            "SELECT a.id, b.id, b.x FROM a LEFT JOIN b ON b.k = a.k CROSS JOIN c ON b.x IS NULL ORDER BY a.id, b.id, c.id",
            // Rule 5: constant term runs once before the rows.
            "SELECT a.id FROM a CROSS JOIN b WHERE 0 AND abs(a.v) >= 0",
            "SELECT a.id FROM a CROSS JOIN b WHERE 1 AND a.id = 1 ORDER BY a.id, b.id",
        ],
    );
    // Rule 4 exact case with only (1, 5) in b (no NULL row for k=1): must give only (2, NULL).
    let exact_dir = TempDir::new("join-place-rule4-exact");
    let exact_db = exact_dir.file("exact.db");
    reference::exec(
        &exact_db,
        "CREATE TABLE a(k INTEGER);
         CREATE TABLE b(k INTEGER, x INTEGER);
         CREATE TABLE c(y INTEGER);
         INSERT INTO a VALUES (1), (2);
         INSERT INTO b VALUES (1, 5);
         INSERT INTO c VALUES (1);",
    )
    .unwrap();
    same(
        &exact_db,
        &[
            "SELECT a.k, b.x FROM a LEFT JOIN b ON b.k = a.k JOIN c ON b.x IS NULL",
            "SELECT a.k, b.x FROM a LEFT JOIN b ON b.k = a.k CROSS JOIN c ON b.x IS NULL",
            "SELECT a.k, b.x FROM a LEFT JOIN b ON b.k = a.k WHERE b.x IS NULL",
        ],
    );
}

#[test]
fn unindexed_or_unsafe_key_equality_runs_before_other_table_terms() {
    for (name, pragma) in [
        ("utf8", ""),
        ("utf16le", "PRAGMA encoding = 'UTF-16le';"),
        ("utf16be", "PRAGMA encoding = 'UTF-16be';"),
    ] {
        let dir = TempDir::new(&format!("join-place-key-first-{name}"));
        let db = dir.file("kf.db");
        reference::exec(
            &db,
            &format!(
                "{pragma}
                 CREATE TABLE a(id INTEGER PRIMARY KEY, v INTEGER);
                 CREATE TABLE b(id INTEGER PRIMARY KEY, x INTEGER, v INTEGER);
                 CREATE INDEX bx ON b(x);
                 INSERT INTO a VALUES (1, 1), (2, 7);
                 INSERT INTO b VALUES (1, 1, 5), (2, 2, -9223372036854775808);"
            ),
        )
        .unwrap();
        same(
            &db,
            &[
                "SELECT a.id, b.id FROM a CROSS JOIN b ON abs(a.v) >= 0 AND b.id = a.v WHERE abs(b.v) >= 0",
                "SELECT a.id, b.id FROM a CROSS JOIN b ON b.x = a.v WHERE abs(b.v) >= 0",
                "SELECT a.id, b.id FROM a CROSS JOIN b WHERE abs(b.v) >= 0 AND b.id = a.v",
            ],
        );
    }
}

#[test]
fn outer_term_raise_stops_same_writes_as_reference() {
    for (label, inner_row) in [("hit", "INSERT INTO b VALUES (1, 10);"), ("miss", "")] {
        let setup = format!(
            "CREATE TABLE a(id INTEGER PRIMARY KEY, v INTEGER);
             CREATE TABLE b(id INTEGER PRIMARY KEY, y INTEGER);
             INSERT INTO a VALUES (1, 1);
             {inner_row}
             CREATE TABLE log(w INTEGER);
             CREATE TRIGGER t_where BEFORE INSERT ON log BEGIN
               SELECT 1 FROM a CROSS JOIN b ON b.id = a.v
                 WHERE (a.v < 0 OR RAISE(ABORT, 'outer where'));
             END;
             CREATE TABLE log2(w INTEGER);
             CREATE TRIGGER t_on BEFORE INSERT ON log2 BEGIN
               SELECT 1 FROM a CROSS JOIN b ON b.id = a.v
                 CROSS JOIN b AS c ON (a.v < 0 OR RAISE(ABORT, 'outer on'));
             END;"
        );
        let twins = Twins::new(&format!("join-place-raise-{label}"), &setup);
        assert!(!twins.step("INSERT INTO log VALUES (1)"), "{label} where");
        assert!(!twins.step("INSERT INTO log2 VALUES (1)"), "{label} on");
        twins.compare(&["log", "log2"]);
    }
}
