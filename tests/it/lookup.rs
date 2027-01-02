//! Rowid and index lookups in `SELECT`, `UPDATE`, `DELETE` and trigger bodies:
//! page read counts and differential tests against SQLite 3.54.1.

use crate::differential::{same, same_error};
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
        let page_type = bytes[offset + header_offset];
        match page_type {
            0x0d => return depth, // leaf table B-tree page
            0x05 => {
                // interior table B-tree page: follow the right-most child pointer.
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

/// The number of pages that `sql` reads on `db`.
fn reads(db: &mut Database, sql: &str) -> u64 {
    let before = db.pages_read();
    db.query(sql).unwrap();
    db.pages_read() - before
}

/// Build a 20,000-row table with a 200-byte text column and an index on `k`.
fn setup_large(dir: &TempDir) -> std::path::PathBuf {
    let db = dir.file("large.db");
    reference::exec(
        &db,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER, b TEXT);
         CREATE INDEX t_k ON t(k);
         WITH RECURSIVE q(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM q WHERE i < 20000)
           INSERT INTO t SELECT i, i, printf('%0200d', i) FROM q;
         CREATE TABLE s(x INTEGER);
         CREATE TRIGGER s_after AFTER INSERT ON s BEGIN
           UPDATE t SET b = 'tr' WHERE id = NEW.x;
         END;",
    )
    .unwrap();
    db
}

#[test]
fn select_update_and_delete_read_one_path_on_20000_rows() {
    let dir = TempDir::new("lookup-pages-20k");
    let db_path = setup_large(&dir);
    let mut db = Database::open(&db_path).unwrap();
    let root_row = db
        .query("SELECT rootpage FROM sqlite_schema WHERE type = 'table' AND name = 't'")
        .unwrap();
    let root_page = match root_row.rows[0][0] {
        rsqlite::Value::Integer(p) => p as u32,
        ref other => panic!("unexpected rootpage: {other:?}"),
    };
    let tree_depth = table_tree_depth(&db_path, root_page);
    let schema_pages = 1u64;
    let max_select = tree_depth + schema_pages;

    let scan = reads(&mut db, "SELECT count(*) FROM t");
    assert!(scan > 500, "expected large table scan, got {scan} pages");

    // SELECT by rowid must read no more than tree depth + schema pages.
    for sql in [
        "SELECT b FROM t WHERE id = 77",
        "SELECT b FROM t WHERE rowid = 77",
        "SELECT b FROM t WHERE oid = 77",
        "SELECT b FROM t WHERE _rowid_ = 77",
        "SELECT b FROM t WHERE id = '77'",
        "SELECT b FROM t WHERE id = 77.0",
        "SELECT b FROM t WHERE id = 77.5",
        "SELECT b FROM t WHERE id = 'abc'",
        "SELECT b FROM t WHERE id = x'3737'",
        "SELECT b FROM t WHERE id = NULL",
        "SELECT b FROM t WHERE id = 1e300",
        "SELECT b FROM t WHERE id = 9223372036854775807",
        "SELECT b FROM t WHERE id = 999999",
    ] {
        let count = reads(&mut db, sql);
        assert!(
            count <= max_select,
            "{sql}: read {count} pages, expected <= {max_select} (depth {tree_depth} + schema {schema_pages})"
        );
    }

    // UPDATE by rowid: find pages separate from write pages.
    let find_upd_id = reads(
        &mut db,
        "UPDATE t SET b = 'no' WHERE id = 77 AND b = 'no-match'",
    );
    let total_upd_id = reads(&mut db, "UPDATE t SET b = 'changed' WHERE id = 77");
    let write_upd_id = total_upd_id.saturating_sub(find_upd_id);
    assert!(
        find_upd_id <= max_select,
        "UPDATE find by rowid read {find_upd_id} pages, expected <= {max_select}"
    );
    assert!(
        write_upd_id <= 20,
        "UPDATE write by rowid read {write_upd_id} extra pages"
    );

    // DELETE by rowid: find pages separate from write pages.
    let find_del_id = reads(&mut db, "DELETE FROM t WHERE id = 78 AND b = 'no-match'");
    let total_del_id = reads(&mut db, "DELETE FROM t WHERE id = 78");
    let write_del_id = total_del_id.saturating_sub(find_del_id);
    assert!(
        find_del_id <= max_select,
        "DELETE find by rowid read {find_del_id} pages, expected <= {max_select}"
    );
    assert!(
        write_del_id <= 20,
        "DELETE write by rowid read {write_del_id} extra pages"
    );

    // UPDATE and DELETE by secondary index: find pages separate from write pages.
    let find_upd_k = reads(
        &mut db,
        "UPDATE t SET b = 'no' WHERE k = 79 AND b = 'no-match'",
    );
    let total_upd_k = reads(&mut db, "UPDATE t SET b = 'changed' WHERE k = 79");
    let write_upd_k = total_upd_k.saturating_sub(find_upd_k);
    assert!(
        find_upd_k <= 20,
        "UPDATE find by index read {find_upd_k} pages (scan {scan})"
    );
    assert!(
        write_upd_k <= 20,
        "UPDATE write by index read {write_upd_k} extra pages (scan {scan})"
    );

    let find_del_k = reads(&mut db, "DELETE FROM t WHERE k = 80 AND b = 'no-match'");
    let total_del_k = reads(&mut db, "DELETE FROM t WHERE k = 80");
    let write_del_k = total_del_k.saturating_sub(find_del_k);
    assert!(
        find_del_k <= 20,
        "DELETE find by index read {find_del_k} pages (scan {scan})"
    );
    assert!(
        write_del_k <= 20,
        "DELETE write by index read {write_del_k} extra pages (scan {scan})"
    );

    // Trigger body UPDATE WHERE id = NEW.x.
    let trig_reads = reads(&mut db, "INSERT INTO s VALUES (77)");
    assert!(
        trig_reads <= 25,
        "trigger UPDATE by rowid read {trig_reads} pages (scan {scan})"
    );
}

#[test]
fn rowid_values_match_the_reference() {
    let dir = TempDir::new("lookup-values");
    let db = dir.file("values.db");
    reference::exec(
        &db,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER, b TEXT);
         CREATE INDEX t_k ON t(k);
         INSERT INTO t VALUES
           (-9223372036854775808, 1, 'min'),
           (0, 2, 'zero'),
           (77, 3, 'seventy-seven'),
           (9007199254740992, 4, 'two53'),
           (9007199254740993, 5, 'two53plus1'),
           (9223372036854775807, 6, 'max');",
    )
    .unwrap();
    let probes = [
        "77",
        "'77'",
        "' 77 '",
        "'+77'",
        "'77.0'",
        "'77.5'",
        "77.0",
        "77.5",
        "'abc'",
        "x'3737'",
        "NULL",
        "1e300",
        "-1e300",
        "0",
        "-0.0",
        "9007199254740992.0",
        "9007199254740993",
        "9223372036854775807",
        "9223372036854775808.0",
        "-9223372036854775808",
        "-9223372036854775808.0",
        "999999",
    ];
    let mut selects = Vec::new();
    for probe in probes {
        selects.push(format!("SELECT id, b FROM t WHERE id = {probe}"));
        selects.push(format!("SELECT id, b FROM t WHERE rowid = {probe}"));
        selects.push(format!("SELECT id, b FROM t WHERE {probe} = id"));
    }
    selects.extend([
        "SELECT id, b FROM t WHERE id == 77".to_string(),
        "SELECT id, b FROM t WHERE oid = 77".to_string(),
        "SELECT id, b FROM t WHERE _rowid_ = 77".to_string(),
        "SELECT id, b FROM t WHERE t.id = 77".to_string(),
        "SELECT x.id, x.b FROM t x WHERE x.id = 77".to_string(),
    ]);
    crate::differential::same_all(&db, &selects);

    // The same probes in UPDATE and DELETE, each starting from a fresh copy
    // so an earlier match cannot mask a later probe.
    let setup = "CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER, b TEXT);
        CREATE INDEX t_k ON t(k);
        INSERT INTO t VALUES
          (-9223372036854775808, 1, 'min'),
          (0, 2, 'zero'),
          (77, 3, 'seventy-seven'),
          (9007199254740992, 4, 'two53'),
          (9007199254740993, 5, 'two53plus1'),
          (9223372036854775807, 6, 'max');";
    for (index, probe) in probes.iter().enumerate() {
        let upd_twins = Twins::new(&format!("lookup-val-upd-{index}"), setup);
        assert!(upd_twins.step(&format!("UPDATE t SET b = b || '!' WHERE id = {probe}")));
        upd_twins.compare(&["t"]);

        let del_twins = Twins::new(&format!("lookup-val-del-{index}"), setup);
        assert!(del_twins.step(&format!("DELETE FROM t WHERE id = {probe}")));
        del_twins.compare(&["t"]);
    }
}

#[test]
fn composite_index_preserves_rowid_order_on_write() {
    let setup = "CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER, b INTEGER);
        CREATE INDEX i ON t(k, b);
        INSERT INTO t VALUES (1, 5, 20), (2, 5, 10);";
    // Moving rowid +1 must fail on row 1 -> 2, not succeed by moving row 2 first.
    let err_twins = Twins::new("lookup-comp-err", setup);
    assert!(!err_twins.step("UPDATE t SET id = id + 1 WHERE k = 5"));
    err_twins.compare(&["t"]);

    // UPDATE OR IGNORE must skip row 1 and move row 2 -> 3.
    let ign_twins = Twins::new("lookup-comp-ign", setup);
    assert!(ign_twins.step("UPDATE OR IGNORE t SET id = id + 1 WHERE k = 5"));
    ign_twins.compare(&["t"]);

    // DELETE ... RETURNING id must emit rowids in ascending order (1, 2).
    let dir = TempDir::new("lookup-comp-ret");
    let ret_db = dir.file("ret.db");
    reference::exec(&ret_db, setup).unwrap();
    let want = reference::query(&ret_db, "DELETE FROM t WHERE k = 5 RETURNING id").unwrap();
    let ret_ours = dir.file("ret_ours.db");
    reference::exec(&ret_ours, setup).unwrap();
    let got: Vec<Vec<reference::Val>> = Database::open(&ret_ours)
        .unwrap()
        .query("DELETE FROM t WHERE k = 5 RETURNING id")
        .unwrap()
        .rows
        .iter()
        .map(|row| row.iter().map(reference::to_val).collect())
        .collect();
    assert_eq!(got, want);

    // AFTER DELETE trigger must fire in ascending rowid order (1, 2).
    let trig_setup = "CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER, b INTEGER);
        CREATE INDEX i ON t(k, b);
        CREATE TABLE log(id INTEGER);
        CREATE TRIGGER t_del AFTER DELETE ON t BEGIN
          INSERT INTO log VALUES (OLD.id);
        END;
        INSERT INTO t VALUES (1, 5, 20), (2, 5, 10);";
    let trig_twins = Twins::new("lookup-comp-trig", trig_setup);
    assert!(trig_twins.step("DELETE FROM t WHERE k = 5"));
    trig_twins.compare(&["t", "log"]);

    // Real UNIQUE conflict with UPDATE OR IGNORE through a composite index.
    let uniq_setup = "CREATE TABLE u(id INTEGER PRIMARY KEY, k INTEGER, e INTEGER UNIQUE);
        CREATE INDEX u_ke ON u(k, e);
        INSERT INTO u VALUES (1, 5, 20), (2, 5, 10);";
    let uniq_twins = Twins::new("lookup-uniq-ign", uniq_setup);
    assert!(uniq_twins.step("UPDATE OR IGNORE u SET e = 9 WHERE k = 5"));
    uniq_twins.compare(&["u"]);
}

#[test]
fn missing_rowid_before_overflow_row_reads_only_tree_path() {
    let dir = TempDir::new("lookup-missing-overflow");
    let db_path = dir.file("overflow.db");
    reference::exec(
        &db_path,
        "PRAGMA page_size = 4096;
         CREATE TABLE t(id INTEGER PRIMARY KEY, b BLOB);
         WITH RECURSIVE q(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM q WHERE i < 20001)
           INSERT INTO t SELECT i, zeroblob(100) FROM q WHERE i != 77;
         UPDATE t SET b = zeroblob(1048576) WHERE id = 78;",
    )
    .unwrap();
    let mut db = Database::open(&db_path).unwrap();
    let root_row = db
        .query("SELECT rootpage FROM sqlite_schema WHERE type = 'table' AND name = 't'")
        .unwrap();
    let root_page = match root_row.rows[0][0] {
        rsqlite::Value::Integer(p) => p as u32,
        ref other => panic!("unexpected rootpage: {other:?}"),
    };
    let max_reads = table_tree_depth(&db_path, root_page) + 1;
    for sql in [
        "SELECT id FROM t WHERE id = 77",
        "UPDATE t SET b = x'' WHERE id = 77",
        "DELETE FROM t WHERE id = 77",
    ] {
        let count = reads(&mut db, sql);
        assert!(
            count <= max_reads,
            "{sql}: read {count} pages, expected <= {max_reads}"
        );
    }
}

#[test]
fn composite_index_select_and_trigger_keep_index_order() {
    let dir = TempDir::new("lookup-comp-select");
    let db = dir.file("sel.db");
    reference::exec(
        &db,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER, b INTEGER);
         CREATE INDEX i ON t(k, b);
         INSERT INTO t VALUES (1, 5, 9223372036854775807), (2, 5, 1), (3, 5, -1);",
    )
    .unwrap();
    same(
        &db,
        &[
            "SELECT id FROM t WHERE k = 5 LIMIT 1",
            "SELECT id FROM t WHERE k = 5",
            "SELECT sum(b) FROM t WHERE k = 5",
        ],
    );

    let trig_setup = "CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER, b INTEGER);
        CREATE INDEX i ON t(k, b);
        INSERT INTO t VALUES (1, 5, 9223372036854775807), (2, 5, 1), (3, 5, -1);
        CREATE TABLE s(x INTEGER);
        CREATE TABLE log(v INTEGER);
        CREATE TRIGGER s_ins AFTER INSERT ON s BEGIN
          INSERT INTO log SELECT id FROM t WHERE k = NEW.x LIMIT 1;
          INSERT INTO log SELECT sum(b) FROM t WHERE k = NEW.x;
        END;";
    let twins = Twins::new("lookup-comp-select-trig", trig_setup);
    assert!(twins.step("INSERT INTO s VALUES (5)"));
    twins.compare(&["log"]);

    // Trigger body UPDATE / DELETE on a composite index must also keep rowid order.
    let trig_write_setup = "CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER, b INTEGER);
        CREATE INDEX i ON t(k, b);
        INSERT INTO t VALUES (1, 5, 20), (2, 5, 10);
        CREATE TABLE s(x INTEGER);
        CREATE TABLE log(id INTEGER);
        CREATE TRIGGER t_del AFTER DELETE ON t BEGIN
          INSERT INTO log VALUES (OLD.id);
        END;
        CREATE TRIGGER s_upd AFTER INSERT ON s BEGIN
          UPDATE OR IGNORE t SET id = id + 1 WHERE k = NEW.x;
          DELETE FROM t WHERE k = NEW.x;
        END;";
    let write_twins = Twins::new("lookup-comp-write-trig", trig_write_setup);
    assert!(write_twins.step("INSERT INTO s VALUES (5)"));
    write_twins.compare(&["t", "log"]);
}

#[test]
fn missing_rowid_at_end_of_leaf_reads_only_tree_path() {
    let dir = TempDir::new("lookup-missing-leaf-end");
    let db_path = dir.file("leaf_end.db");
    // Build the table and delete row 19 (last row of its leaf) in rsqlite so
    // the parent keeps separator 19 over the left leaf [1..=18].
    {
        let mut db = Database::open(&db_path).unwrap();
        db.query(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, b BLOB);
             INSERT INTO t WITH RECURSIVE q(i) AS
               (SELECT 1 UNION ALL SELECT i + 1 FROM q WHERE i < 20001)
               SELECT i, zeroblob(200) FROM q;
             DELETE FROM t WHERE id = 19;",
        )
        .unwrap();
    }
    let mut db = Database::open(&db_path).unwrap();
    let root_row = db
        .query("SELECT rootpage FROM sqlite_schema WHERE type = 'table' AND name = 't'")
        .unwrap();
    let root_page = match root_row.rows[0][0] {
        rsqlite::Value::Integer(p) => p as u32,
        ref other => panic!("unexpected rootpage: {other:?}"),
    };
    let max_reads = table_tree_depth(&db_path, root_page) + 1;
    // Reopen before each statement so each measurement starts with a cold cache.
    for sql in [
        "SELECT id FROM t WHERE id = 19",
        "UPDATE t SET b = x'' WHERE id = 19",
        "DELETE FROM t WHERE id = 19",
    ] {
        let mut cold = Database::open(&db_path).unwrap();
        let count = reads(&mut cold, sql);
        assert!(
            count <= max_reads,
            "{sql}: read {count} pages, expected <= {max_reads}"
        );
    }
    // Neighbours 18 and 20 are still found within the same bound.
    for (id, want) in [(18, 18), (20, 20)] {
        let mut cold = Database::open(&db_path).unwrap();
        let before = cold.pages_read();
        let rows = cold
            .query(&format!("SELECT id FROM t WHERE id = {id}"))
            .unwrap()
            .rows;
        let count = cold.pages_read() - before;
        assert_eq!(rows, vec![vec![rsqlite::Value::Integer(want)]]);
        assert!(
            count <= max_reads,
            "SELECT id={id}: read {count} pages, expected <= {max_reads}"
        );
    }
}

#[test]
fn update_moving_a_row_and_index_equality_match_the_reference() {
    let setup = "CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER, e INTEGER, b TEXT);
        CREATE INDEX t_k ON t(k);
        CREATE INDEX t_e ON t(e);
        INSERT INTO t VALUES
          (1, 5, 5, 'a'),
          (2, 5, 5, 'b'),
          (3, 5, 5, 'c'),
          (10, 10, 5, 'd'),
          (11, 10, 5, 'e'),
          (77, 77, 9, 'seventy-seven'),
          (78, 78, 9, 'seventy-eight');";
    let twins = Twins::new("lookup-move", setup);
    assert!(twins.step("UPDATE t SET id = 79 WHERE id = 77"));
    twins.compare(&["t"]);
    assert!(!twins.step("UPDATE t SET id = 78 WHERE id = 79"));
    twins.compare(&["t"]);
    for sql in [
        // Row moves forward by rowid.
        "UPDATE t SET id = id + 1 WHERE id = 79",
        // Move onto an existing rowid.
        "UPDATE OR REPLACE t SET id = 78 WHERE id = 80",
        // Multiple rows matched by index, moving the rowid and the indexed key.
        "UPDATE t SET id = id + 100 WHERE k = 5",
        "UPDATE t SET k = k + 1, b = b || '!' WHERE k = 5",
        "UPDATE t SET k = 6, b = b || '?' WHERE k = 6",
        // UPDATE OR IGNORE with equality on an indexed column (matches #316 comment).
        "UPDATE OR IGNORE t SET e = 9 WHERE e = 5",
        // Moving onto the next row in the same index match set.
        "UPDATE OR REPLACE t SET id = id + 1 WHERE k = 10",
        "DELETE FROM t WHERE k = 6",
        "DELETE FROM t WHERE id = 78",
    ] {
        assert!(twins.step(sql), "{sql}");
        twins.compare(&["t"]);
    }
}

#[test]
fn other_where_terms_and_errors_match_the_reference() {
    let dir = TempDir::new("lookup-errors");
    let db = dir.file("errors.db");
    reference::exec(
        &db,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER, v INTEGER);
         CREATE INDEX t_k ON t(k);
         INSERT INTO t VALUES (1, 5, -9223372036854775808), (2, 5, 10), (3, 7, 20);
         CREATE TABLE tr(rowid TEXT, v INTEGER);
         INSERT INTO tr VALUES ('1', 100), ('2', 200);",
    )
    .unwrap();
    same(
        &db,
        &[
            "SELECT v FROM t WHERE id = 2 AND k = 5",
            "SELECT v FROM t WHERE id = 2 AND k = 9",
            "SELECT v FROM t WHERE k = 5 AND id = 2",
            "SELECT v FROM t WHERE id = 2 AND id = 3",
            "SELECT v FROM t WHERE abs(v) AND id = 2",
            "SELECT v FROM t WHERE abs(v) AND id = 77.5",
            "SELECT v FROM t WHERE abs(v) AND id = NULL",
            "SELECT v FROM t WHERE abs(v) AND id = 'abc'",
            "SELECT v FROM t WHERE abs(v) AND id = x'31'",
            "SELECT v FROM tr WHERE rowid = 1",
            "SELECT v FROM tr WHERE rowid = '1'",
        ],
    );
    for sql in [
        "SELECT v FROM t WHERE id = 1 AND nosuch = 1",
        "SELECT v FROM t WHERE id = 1 AND other.id = 1",
        "SELECT v FROM t WHERE id = 1 AND abs(v)",
        "SELECT v FROM t WHERE k = 5 AND abs(v)",
        "SELECT v FROM t WHERE id = 2 AND abs(-9223372036854775808)",
        "UPDATE t SET k = 9 WHERE id = 1 AND nosuch = 1",
        "UPDATE t SET k = 9 WHERE id = 1 AND abs(v)",
        "UPDATE t SET k = 9 WHERE k = 5 AND abs(v)",
        "UPDATE t SET k = 9 WHERE id = 2 AND abs(-9223372036854775808)",
        "DELETE FROM t WHERE id = 1 AND abs(v)",
        "DELETE FROM t WHERE k = 5 AND abs(v)",
        "DELETE FROM t WHERE id = 2 AND nosuch = 1",
    ] {
        same_error(&db, sql);
    }

    // Failed UPDATE/DELETE must leave the table unchanged.
    let mut database = Database::open(&db).unwrap();
    assert_eq!(
        database
            .query("SELECT id, k, v FROM t ORDER BY id")
            .unwrap()
            .rows
            .len(),
        3
    );
}

#[test]
fn trigger_bodies_match_the_reference() {
    let setup = "CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER, b TEXT);
        CREATE INDEX t_k ON t(k);
        INSERT INTO t VALUES (1, 10, 'one'), (77, 20, 'seventy-seven'), (99, 30, 'ninety-nine');
        CREATE TABLE s(x);
        CREATE TABLE log(b TEXT);
        CREATE TRIGGER s_ins AFTER INSERT ON s BEGIN
          UPDATE t SET b = 'up' WHERE id = NEW.x;
          INSERT INTO log SELECT b FROM t WHERE id = NEW.x;
          DELETE FROM t WHERE k = NEW.x;
        END;";
    let twins = Twins::new("lookup-trigger", setup);
    for val in [
        "77",
        "'77'",
        "77.0",
        "77.5",
        "'abc'",
        "NULL",
        "20",
        "9223372036854775807",
        "999",
    ] {
        assert!(
            twins.step(&format!("INSERT INTO s VALUES ({val})")),
            "{val}"
        );
        twins.compare(&["t", "s", "log"]);
    }
}

#[test]
fn utf16_index_lookups_match_the_reference() {
    for (label, encoding) in [("utf16le", "UTF-16le"), ("utf16be", "UTF-16be")] {
        // File 1: ASCII keys in a multi-page index (2000 rows).
        let ascii_dir = TempDir::new(&format!("lookup-{label}-ascii"));
        let ascii_db = ascii_dir.file("ascii.db");
        reference::exec(
            &ascii_db,
            &format!(
                "PRAGMA encoding = '{encoding}';
                 CREATE TABLE p(id INTEGER PRIMARY KEY, k TEXT, v TEXT);
                 CREATE INDEX p_k ON p(k);
                 CREATE TABLE u(k TEXT UNIQUE, v TEXT);
                 CREATE TABLE tpk(k TEXT PRIMARY KEY, v TEXT);
                 CREATE TABLE nt(n INTEGER, k TEXT, v TEXT);
                 CREATE INDEX nt_nk ON nt(n, k);
                 CREATE TABLE ut(k, v);
                 CREATE INDEX ut_k ON ut(k);
                 WITH RECURSIVE q(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM q WHERE i < 2000)
                   INSERT INTO p SELECT i, 'key' || i, 'val' || i FROM q;
                 INSERT INTO u SELECT k, v FROM p WHERE id <= 200;
                 INSERT INTO tpk SELECT k, v FROM p WHERE id <= 200;
                 INSERT INTO nt SELECT id, k, v FROM p WHERE id <= 200;
                 INSERT INTO ut SELECT k, v FROM p WHERE id <= 200;
                 CREATE TABLE o(k TEXT);
                 INSERT INTO o VALUES ('key7'), ('key1999'), ('missing');"
            ),
        )
        .unwrap();
        same(
            &ascii_db,
            &[
                "SELECT v FROM p WHERE k = 'key7'",
                "SELECT v FROM p WHERE k = 'key1999'",
                "SELECT v FROM p WHERE k = 'missing'",
                "SELECT v FROM p WHERE +k = 'key7'",
                "SELECT v FROM p WHERE k = NULL",
                "SELECT v FROM u WHERE k = 'key7'",
                "SELECT v FROM u WHERE k = 'missing'",
                "SELECT v FROM tpk WHERE k = 'key7'",
                "SELECT v FROM tpk WHERE k = 'missing'",
                "SELECT v FROM nt WHERE n = 7 ORDER BY k",
                "SELECT v FROM nt WHERE n = 99999",
                "SELECT v FROM ut WHERE k = 'key7'",
                "SELECT v FROM ut WHERE k = 'missing'",
                "SELECT (SELECT v FROM p WHERE k = 'key7')",
                "SELECT (SELECT v FROM p WHERE k = 'missing')",
                "SELECT o.k, p.v FROM o JOIN p ON p.k = o.k ORDER BY o.k",
                "SELECT o.k, p.v FROM o LEFT JOIN p ON p.k = o.k ORDER BY o.k",
                "SELECT o.k, p.v FROM o CROSS JOIN p ON p.k = o.k ORDER BY o.k",
            ],
        );

        // File 2: empty, ASCII, 2-byte, 3-byte, and 4-byte UTF-8 characters.
        let mixed_dir = TempDir::new(&format!("lookup-{label}-mixed"));
        let mixed_db = mixed_dir.file("mixed.db");
        reference::exec(
            &mixed_db,
            &format!(
                "PRAGMA encoding = '{encoding}';
                 CREATE TABLE p(id INTEGER PRIMARY KEY, k TEXT, v TEXT);
                 CREATE INDEX p_k ON p(k);
                 CREATE TABLE u(k TEXT UNIQUE, v TEXT);
                 CREATE TABLE tpk(k TEXT PRIMARY KEY, v TEXT);
                 CREATE TABLE nt(n INTEGER, k TEXT, v TEXT);
                 CREATE INDEX nt_nk ON nt(n, k);
                 CREATE TABLE ut(k, v);
                 CREATE INDEX ut_k ON ut(k);
                 INSERT INTO p VALUES
                   (1, '', 'empty'),
                   (2, 'abc', 'ascii'),
                   (3, 'café', 'two'),
                   (4, '中文字', 'three'),
                   (5, '😀🎉', 'four');
                 INSERT INTO u SELECT k, v FROM p;
                 INSERT INTO tpk SELECT k, v FROM p;
                 INSERT INTO nt SELECT id, k, v FROM p;
                 INSERT INTO nt VALUES (1, 'café', 'dup-one');
                 INSERT INTO ut SELECT k, v FROM p;
                 CREATE TABLE o(k TEXT);
                 INSERT INTO o VALUES (''), ('café'), ('中文字'), ('😀🎉'), ('nope');"
            ),
        )
        .unwrap();
        let mut queries = Vec::new();
        for key in ["", "abc", "café", "中文字", "😀🎉", "nope", "🚀"] {
            queries.push(format!("SELECT v FROM p WHERE k = '{key}'"));
            queries.push(format!("SELECT v FROM p WHERE +k = '{key}'"));
            queries.push(format!("SELECT v FROM u WHERE k = '{key}'"));
            queries.push(format!("SELECT v FROM tpk WHERE k = '{key}'"));
            queries.push(format!("SELECT v FROM ut WHERE k = '{key}'"));
            queries.push(format!("SELECT (SELECT v FROM p WHERE k = '{key}')"));
        }
        for n in [1, 2, 3, 4, 5, 99] {
            queries.push(format!("SELECT v FROM nt WHERE n = {n} ORDER BY v"));
        }
        queries.push("SELECT o.k, p.v FROM o JOIN p ON p.k = o.k ORDER BY o.rowid".into());
        queries.push("SELECT o.k, p.v FROM o LEFT JOIN p ON p.k = o.k ORDER BY o.rowid".into());
        queries.push("SELECT o.k, p.v FROM o CROSS JOIN p ON p.k = o.k ORDER BY o.rowid".into());
        let refs: Vec<&str> = queries.iter().map(String::as_str).collect();
        same(&mixed_db, &refs);
    }
}

#[test]
fn utf16_rowid_lookup_still_reads_one_path() {
    for (label, encoding) in [("utf16le", "UTF-16le"), ("utf16be", "UTF-16be")] {
        let dir = TempDir::new(&format!("lookup-{label}-rowid-pages"));
        let db_path = dir.file("rowid20k.db");
        reference::exec(
            &db_path,
            &format!(
                "PRAGMA encoding = '{encoding}';
                 PRAGMA page_size = 4096;
                 CREATE TABLE p(id INTEGER PRIMARY KEY, k TEXT, b BLOB);
                 CREATE INDEX p_k ON p(k);
                 WITH RECURSIVE q(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM q WHERE i < 20000)
                   INSERT INTO p SELECT i, 'k' || i, zeroblob(200) FROM q;"
            ),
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
        let tree_depth = table_tree_depth(&db_path, root_page);
        let max_select = tree_depth + 1;

        let mut cold = Database::open(&db_path).unwrap();
        let before = cold.pages_read();
        let res = cold.query("SELECT id FROM p WHERE id = 77").unwrap();
        let count = cold.pages_read() - before;
        assert_eq!(res.rows, vec![vec![rsqlite::Value::Integer(77)]]);
        assert!(
            count <= max_select,
            "{label}: rowid lookup read {count} pages, expected <= {max_select}"
        );

        let fallback = cold.query("SELECT id FROM p WHERE k = 'k77'").unwrap();
        assert_eq!(fallback.rows, vec![vec![rsqlite::Value::Integer(77)]]);
    }
}
