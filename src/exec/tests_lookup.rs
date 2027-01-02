//! Tests of the lookup by index.

use std::path::PathBuf;

use crate::btree::delete_row;
use crate::db::Database;
use crate::schema::read_schema;
use crate::sql::{CompareOp, Expr};
use crate::storage::{MemStorage, Pager};
use crate::value::Value;

use super::lookup::index_rows;
use super::table::Table;

/// A database file that a test removes at the end.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let path =
            std::env::temp_dir().join(format!("rsqlite-lookup-{}-{name}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        Scratch(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(self.0.with_extension("db-journal"));
    }
}

const INDEX_A: &str = "CREATE INDEX t_a ON t(a);";

/// A table of `rows` rows: `a` is `i % 500`, `b` is one of three texts, and
/// `c` is a unique text of 200 characters, so the rows take many pages.
fn table_setup(rows: usize) -> String {
    let values: Vec<String> = (0..rows)
        .map(|i| format!("({}, 'x{}', '{:0>200}')", i % 500, i % 3, i))
        .collect();
    format!(
        "CREATE TABLE t(a INTEGER, b TEXT, c); INSERT INTO t VALUES {};",
        values.join(",")
    )
}

/// Two databases with the same rows: `indexed` has `index_sql`, `plain` has
/// no index.
fn pair(index_sql: &str, rows: usize) -> (Database, Database) {
    let setup = table_setup(rows);
    let mut plain = Database::from_storage(Box::new(MemStorage::new(Vec::new()))).unwrap();
    plain.query(&setup).unwrap();
    let mut indexed = Database::from_storage(Box::new(MemStorage::new(Vec::new()))).unwrap();
    indexed.query(&setup).unwrap();
    indexed.query(index_sql).unwrap();
    (indexed, plain)
}

/// The result of `sql` on both databases, which must be the same: the rows,
/// or the error text.
fn same(
    indexed: &mut Database,
    plain: &mut Database,
    sql: &str,
) -> Result<Vec<Vec<Value>>, String> {
    let got = indexed
        .query(sql)
        .map(|result| result.rows)
        .map_err(|e| e.to_string());
    let want = plain
        .query(sql)
        .map(|result| result.rows)
        .map_err(|e| e.to_string());
    assert_eq!(got, want, "{sql}");
    got
}

/// The number of page reads of one query.
fn reads(db: &mut Database, sql: &str) -> u64 {
    let before = db.pages_read();
    db.query(sql).unwrap();
    db.pages_read() - before
}

#[test]
fn an_equality_on_the_first_column_uses_the_index() {
    // A big table: a lookup reads the path of each row it finds, a scan reads all pages.
    let (mut indexed, mut plain) = pair(INDEX_A, 4000);
    let rows = same(&mut indexed, &mut plain, "SELECT c FROM t WHERE a = 7").unwrap();
    assert_eq!(rows.len(), 8);
    let lookup = reads(&mut indexed, "SELECT c FROM t WHERE a = 7");
    let scan = reads(&mut indexed, "SELECT count(*) FROM t");
    assert!(
        lookup * 10 < scan,
        "a lookup read {lookup} pages, a scan {scan}"
    );
}

#[test]
fn an_and_of_terms_keeps_the_other_terms() {
    let (mut indexed, mut plain) = pair(INDEX_A, 2000);
    for sql in [
        "SELECT c FROM t WHERE a = 7 AND b = 'x1'",
        "SELECT c FROM t WHERE b = 'x1' AND a = 7",
        "SELECT c FROM t WHERE (b = 'x1' AND a = 7) AND a = 7",
        "SELECT c FROM t WHERE a = 7 AND a = 8",
    ] {
        same(&mut indexed, &mut plain, sql).unwrap();
    }
    let rows = same(
        &mut indexed,
        &mut plain,
        "SELECT c FROM t WHERE a = 7 AND a = 8",
    )
    .unwrap();
    assert!(rows.is_empty());
}

#[test]
fn a_literal_on_the_left_and_a_qualifier_work() {
    let (mut indexed, mut plain) = pair(INDEX_A, 2000);
    for sql in [
        "SELECT c FROM t WHERE 7 = a",
        "SELECT c FROM t WHERE t.a = 7",
        "SELECT x.c FROM t x WHERE x.a = 7",
    ] {
        same(&mut indexed, &mut plain, sql).unwrap();
    }
    // The other name is not a table name here: the same error without the index.
    assert!(same(
        &mut indexed,
        &mut plain,
        "SELECT c FROM t WHERE other.a = 7"
    )
    .is_err());
}

#[test]
fn the_affinity_of_the_column_converts_the_probe() {
    let (mut indexed, mut plain) =
        pair("CREATE INDEX t_a ON t(a); CREATE INDEX t_b ON t(b);", 2000);
    for sql in [
        "SELECT c FROM t WHERE a = '7'",
        "SELECT c FROM t WHERE a = 7.0",
        "SELECT c FROM t WHERE b = 7",
        "SELECT c FROM t WHERE b = 'x1'",
    ] {
        same(&mut indexed, &mut plain, sql).unwrap();
    }
    let rows = same(&mut indexed, &mut plain, "SELECT c FROM t WHERE a = '7'").unwrap();
    assert_eq!(rows.len(), 4);
}

#[test]
fn a_null_literal_and_no_index_use_a_scan() {
    let (mut indexed, mut plain) = pair(INDEX_A, 2000);
    let rows = same(&mut indexed, &mut plain, "SELECT c FROM t WHERE a = NULL").unwrap();
    assert!(rows.is_empty());
    for sql in [
        "SELECT count(*) FROM t WHERE b = 'x1'",
        "SELECT count(*) FROM t WHERE a > 497",
        "SELECT count(*) FROM t WHERE a = 7 OR a = 8",
        "SELECT count(*) FROM t WHERE a = b",
        "SELECT count(*) FROM t WHERE 7 = 7",
        "SELECT count(*) FROM t",
    ] {
        same(&mut indexed, &mut plain, sql).unwrap();
    }
}

#[test]
fn a_join_does_not_use_the_index() {
    let setup = table_setup(20);
    let mut plain = Database::from_storage(Box::new(MemStorage::new(Vec::new()))).unwrap();
    plain.query(&setup).unwrap();
    let mut indexed = Database::from_storage(Box::new(MemStorage::new(Vec::new()))).unwrap();
    indexed.query(&setup).unwrap();
    indexed.query(INDEX_A).unwrap();
    same(
        &mut indexed,
        &mut plain,
        "SELECT t.c FROM t, t u WHERE t.a = 7 AND u.a = 1",
    )
    .unwrap();
}

#[test]
fn an_index_on_two_columns_works() {
    let (mut indexed, mut plain) = pair("CREATE INDEX t_ab ON t(a, b);", 2000);
    for sql in [
        "SELECT c FROM t WHERE a = 7 ORDER BY c",
        "SELECT c FROM t WHERE a = 7 AND b = 'x2' ORDER BY c",
    ] {
        same(&mut indexed, &mut plain, sql).unwrap();
    }
}

#[test]
fn a_missing_row_is_corrupt() {
    let scratch = Scratch::new("missing");
    {
        let mut db = Database::open(&scratch.0).unwrap();
        db.query("CREATE TABLE t(a INTEGER, c); INSERT INTO t VALUES (1, 'p'), (7, 'q'), (9, 'r')")
            .unwrap();
        db.query(INDEX_A).unwrap();
    }
    // Remove the row with `a = 7` from the table but not from the index.
    let mut pager = Pager::open(&scratch.0).unwrap();
    pager.begin().unwrap();
    let schema = read_schema(&mut pager).unwrap();
    let table = Table::find(&schema, "t").unwrap();
    assert!(delete_row(&mut pager, table.root_page, 2).unwrap());
    pager.commit().unwrap();
    drop(pager);

    let mut db = Database::open(&scratch.0).unwrap();
    let err = db.query("SELECT c FROM t WHERE a = 7").unwrap_err();
    assert!(err.to_string().contains("has no row in the table"), "{err}");
}

/// The term `<qualifier>.a = 7`.
fn equals_seven(qualifier: &str) -> Expr {
    Expr::Compare(
        CompareOp::Eq,
        Box::new(Expr::Column {
            table: Some(qualifier.to_string()),
            name: "a".to_string(),
        }),
        Box::new(Expr::Literal(Value::Integer(7))),
    )
}

#[test]
fn a_qualifier_of_another_table_gives_no_index_rows() {
    let scratch = Scratch::new("qualifier");
    {
        let mut db = Database::open(&scratch.0).unwrap();
        db.query("CREATE TABLE t(a INTEGER, c); INSERT INTO t VALUES (1, 'p'), (7, 'q')")
            .unwrap();
        db.query(INDEX_A).unwrap();
    }
    let mut pager = Pager::open(&scratch.0).unwrap();
    let schema = read_schema(&mut pager).unwrap();
    let table = Table::find(&schema, "t").unwrap();
    // The qualifier of the table: the index finds the row with `a = 7`.
    let term = equals_seven("t");
    let found = index_rows(&mut pager, &table, Some(&term)).unwrap();
    assert_eq!(found.map(|rows| rows.len()), Some(1));
    // The qualifier of another table: the caller reads every row.
    let term = equals_seven("other");
    assert!(index_rows(&mut pager, &table, Some(&term))
        .unwrap()
        .is_none());
}

/// A table of `rows` rows with an `INTEGER PRIMARY KEY` (`id`), an indexed
/// column `k` (`i`), and a 200-byte text column `c` so the rows span many pages.
fn rowid_table_setup(rows: usize) -> String {
    let mut parts = vec![
        "CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER, c TEXT);".to_string(),
        "CREATE INDEX t_k ON t(k);".to_string(),
    ];
    for start in (1..=rows).step_by(500) {
        let end = (start + 499).min(rows);
        let values: Vec<String> = (start..=end)
            .map(|i| format!("({i}, {i}, '{i:0>200}')"))
            .collect();
        parts.push(format!("INSERT INTO t VALUES {};", values.join(",")));
    }
    parts.join(" ")
}

#[test]
fn rowid_lookup_reads_one_path_in_select_update_and_delete() {
    let mut db = Database::from_storage(Box::new(MemStorage::new(Vec::new()))).unwrap();
    db.query(&rowid_table_setup(20_000)).unwrap();
    let scan = reads(&mut db, "SELECT count(*) FROM t");
    assert!(scan > 500, "expected a multi-page table, scan read {scan}");

    // SELECT by rowid alias and rowid synonyms.
    for sql in [
        "SELECT c FROM t WHERE id = 77",
        "SELECT c FROM t WHERE rowid = 77",
        "SELECT c FROM t WHERE oid = 77",
        "SELECT c FROM t WHERE _rowid_ = 77",
        "SELECT c FROM t WHERE 77 = id",
        "SELECT c FROM t WHERE t.id = 77",
        "SELECT x.c FROM t x WHERE x.id = 77",
        "SELECT c FROM t WHERE id = 77 AND k = 77",
        "SELECT c FROM t WHERE k = 77 AND id = 77",
        "SELECT c FROM t WHERE id = 999999",
        "SELECT c FROM t WHERE id = '77'",
        "SELECT c FROM t WHERE id = 77.0",
        "SELECT c FROM t WHERE id = 77.5",
        "SELECT c FROM t WHERE id = 'abc'",
        "SELECT c FROM t WHERE id = x'3737'",
        "SELECT c FROM t WHERE id = NULL",
        "SELECT c FROM t WHERE id = 1e300",
        "SELECT c FROM t WHERE id = 9223372036854775807",
    ] {
        let count = reads(&mut db, sql);
        assert!(count <= 10, "{sql} read {count} pages (scan {scan})");
    }

    // UPDATE and DELETE: separate the find pages from the write pages.
    let find_update_id = reads(
        &mut db,
        "UPDATE t SET c = 'no' WHERE id = 77 AND c = 'no-match'",
    );
    let total_update_id = reads(&mut db, "UPDATE t SET c = 'updated' WHERE id = 77");
    let write_update_id = total_update_id.saturating_sub(find_update_id);
    assert!(
        find_update_id <= 10,
        "UPDATE find by rowid read {find_update_id} pages (scan {scan})"
    );
    assert!(
        write_update_id <= 20,
        "UPDATE write by rowid read {write_update_id} extra pages"
    );

    let find_delete_id = reads(&mut db, "DELETE FROM t WHERE id = 78 AND c = 'no-match'");
    let total_delete_id = reads(&mut db, "DELETE FROM t WHERE id = 78");
    let write_delete_id = total_delete_id.saturating_sub(find_delete_id);
    assert!(
        find_delete_id <= 10,
        "DELETE find by rowid read {find_delete_id} pages (scan {scan})"
    );
    assert!(
        write_delete_id <= 20,
        "DELETE write by rowid read {write_delete_id} extra pages"
    );

    // Secondary index lookup in UPDATE and DELETE.
    let find_update_k = reads(
        &mut db,
        "UPDATE t SET c = 'no' WHERE k = 79 AND c = 'no-match'",
    );
    let total_update_k = reads(&mut db, "UPDATE t SET c = 'updated' WHERE k = 79");
    let write_update_k = total_update_k.saturating_sub(find_update_k);
    assert!(
        find_update_k <= 20,
        "UPDATE find by index read {find_update_k} pages (scan {scan})"
    );
    assert!(
        write_update_k <= 20,
        "UPDATE write by index read {write_update_k} extra pages (scan {scan})"
    );

    let find_delete_k = reads(&mut db, "DELETE FROM t WHERE k = 80 AND c = 'no-match'");
    let total_delete_k = reads(&mut db, "DELETE FROM t WHERE k = 80");
    let write_delete_k = total_delete_k.saturating_sub(find_delete_k);
    assert!(
        find_delete_k <= 20,
        "DELETE find by index read {find_delete_k} pages (scan {scan})"
    );
    assert!(
        write_delete_k <= 20,
        "DELETE write by index read {write_delete_k} extra pages (scan {scan})"
    );
}

#[test]
fn a_trigger_body_uses_rowid_and_index_lookup() {
    let mut db = Database::from_storage(Box::new(MemStorage::new(Vec::new()))).unwrap();
    db.query(&rowid_table_setup(4_000)).unwrap();
    db.query(
        "CREATE TABLE s(x INTEGER);
         CREATE TABLE log(v TEXT);
         CREATE TRIGGER s_after AFTER INSERT ON s BEGIN
           UPDATE t SET c = 'touched' WHERE id = NEW.x;
           INSERT INTO log SELECT c FROM t WHERE id = NEW.x;
           DELETE FROM t WHERE k = NEW.x AND id = NEW.x;
         END;",
    )
    .unwrap();
    let scan = reads(&mut db, "SELECT count(*) FROM t");
    let count = reads(&mut db, "INSERT INTO s VALUES (77)");
    assert!(
        count * 5 < scan,
        "trigger body read {count} pages (scan {scan})"
    );
    assert_eq!(
        db.query("SELECT v FROM log").unwrap().rows,
        vec![vec![Value::Text("touched".into())]]
    );
    assert!(db
        .query("SELECT c FROM t WHERE id = 77")
        .unwrap()
        .rows
        .is_empty());
}

#[test]
fn a_column_named_rowid_is_not_the_internal_rowid() {
    let mut db = Database::from_storage(Box::new(MemStorage::new(Vec::new()))).unwrap();
    db.query(
        "CREATE TABLE tr(rowid TEXT, c TEXT);
         INSERT INTO tr VALUES ('10', 'ten'), ('20', 'twenty');",
    )
    .unwrap();
    assert_eq!(
        db.query("SELECT c FROM tr WHERE rowid = '10'")
            .unwrap()
            .rows,
        vec![vec![Value::Text("ten".into())]]
    );
    assert!(db
        .query("SELECT c FROM tr WHERE rowid = 1")
        .unwrap()
        .rows
        .is_empty());
    // When the column literally named rowid is indexed, it uses that index.
    db.query("CREATE INDEX tr_r ON tr(rowid);").unwrap();
    assert_eq!(
        db.query("SELECT c FROM tr WHERE rowid = '20'")
            .unwrap()
            .rows,
        vec![vec![Value::Text("twenty".into())]]
    );
}

#[test]
fn index_rows_handles_rowid_terms_directly() {
    let scratch = Scratch::new("rowid-direct");
    {
        let mut db = Database::open(&scratch.0).unwrap();
        db.query("CREATE TABLE t(id INTEGER PRIMARY KEY, c); INSERT INTO t VALUES (7, 'q')")
            .unwrap();
    }
    let mut pager = Pager::open(&scratch.0).unwrap();
    let schema = read_schema(&mut pager).unwrap();
    let table = Table::find(&schema, "t").unwrap();
    let eq = |name: &str, value: Value| {
        Expr::Compare(
            CompareOp::Eq,
            Box::new(Expr::Column {
                table: None,
                name: name.to_string(),
            }),
            Box::new(Expr::Literal(value)),
        )
    };
    assert_eq!(
        index_rows(&mut pager, &table, Some(&eq("id", Value::Integer(7))))
            .unwrap()
            .map(|rows| rows.len()),
        Some(1)
    );
    assert_eq!(
        index_rows(&mut pager, &table, Some(&eq("rowid", Value::Integer(8))))
            .unwrap()
            .map(|rows| rows.len()),
        Some(0)
    );
    assert_eq!(
        index_rows(&mut pager, &table, Some(&eq("id", Value::Real(7.5))))
            .unwrap()
            .map(|rows| rows.len()),
        Some(0)
    );
    assert_eq!(
        index_rows(&mut pager, &table, Some(&eq("id", Value::Null)))
            .unwrap()
            .map(|rows| rows.len()),
        Some(0)
    );
    assert!(
        index_rows(&mut pager, &table, Some(&eq("nope", Value::Integer(7))))
            .unwrap()
            .is_none()
    );
}

#[test]
fn composite_index_returns_rows_in_rowid_order() {
    let mut db = Database::from_storage(Box::new(MemStorage::new(Vec::new()))).unwrap();
    db.query(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER, b INTEGER);
         CREATE INDEX i ON t(k, b);
         INSERT INTO t VALUES (1, 5, 20), (2, 5, 10);",
    )
    .unwrap();
    let err = db
        .query("UPDATE t SET id = id + 1 WHERE k = 5")
        .unwrap_err();
    assert_eq!(err.to_string(), "UNIQUE constraint failed: t.id");
    assert_eq!(
        db.query("DELETE FROM t WHERE k = 5 RETURNING id")
            .unwrap()
            .rows,
        vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]
    );
}

#[test]
fn missing_rowid_does_not_read_next_row_overflow_pages() {
    let mut db = Database::from_storage(Box::new(MemStorage::new(Vec::new()))).unwrap();
    db.query(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, b BLOB);
         INSERT INTO t VALUES (1, zeroblob(100)), (78, zeroblob(102400)), (99, zeroblob(100));",
    )
    .unwrap();
    let count = reads(&mut db, "SELECT id FROM t WHERE id = 77");
    assert!(count <= 3, "missing rowid read {count} pages");
}

#[test]
fn composite_index_select_keeps_index_order() {
    let mut db = Database::from_storage(Box::new(MemStorage::new(Vec::new()))).unwrap();
    db.query(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER, b INTEGER);
         CREATE INDEX i ON t(k, b);
         INSERT INTO t VALUES (1, 5, 9223372036854775807), (2, 5, 1), (3, 5, -1);",
    )
    .unwrap();
    assert_eq!(
        db.query("SELECT id FROM t WHERE k = 5 LIMIT 1")
            .unwrap()
            .rows,
        vec![vec![Value::Integer(3)]]
    );
    assert_eq!(
        db.query("SELECT sum(b) FROM t WHERE k = 5").unwrap().rows,
        vec![vec![Value::Integer(9_223_372_036_854_775_807)]]
    );
}

#[test]
fn missing_rowid_at_end_of_leaf_does_not_read_right_sibling() {
    let mut db = Database::from_storage(Box::new(MemStorage::new(Vec::new()))).unwrap();
    db.query(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, b BLOB);
         INSERT INTO t WITH RECURSIVE q(i) AS
           (SELECT 1 UNION ALL SELECT i + 1 FROM q WHERE i < 20001)
           SELECT i, zeroblob(200) FROM q;
         DELETE FROM t WHERE id = 19;",
    )
    .unwrap();
    let count = reads(&mut db, "SELECT id FROM t WHERE id = 19");
    assert!(
        count <= 4,
        "missing rowid at end of leaf read {count} pages"
    );
}
