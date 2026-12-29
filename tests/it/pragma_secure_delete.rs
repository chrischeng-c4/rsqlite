//! Secure deletion of table records and index keys, checked in the file.

use crate::reference::{self, TempDir, Val};
use rsqlite::{Database, Value};
use std::path::Path;

const OLD: &str = "old-synthetic-text-9371";
const NEW: &str = "new-synthetic-text-4826";
const UPDATE: &str = "UPDATE t SET a = 'changed' WHERE id = 1";
const DELETE: &str = "DELETE FROM t WHERE id = 1";

fn has(bytes: &[u8], marker: &str) -> bool {
    bytes
        .windows(marker.len())
        .any(|part| part == marker.as_bytes())
}

fn page_size(bytes: &[u8]) -> usize {
    match u16::from_be_bytes(bytes[16..18].try_into().unwrap()) {
        1 => 65536,
        size => usize::from(size),
    }
}

/// The numbers of pages that contain at least one complete marker.
fn marked_pages(bytes: &[u8], marker: &str) -> Vec<usize> {
    bytes
        .chunks_exact(page_size(bytes))
        .enumerate()
        .filter_map(|(i, page)| has(page, marker).then_some(i + 1))
        .collect()
}

fn field(bytes: &[u8], at: usize) -> usize {
    u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize
}

fn page(bytes: &[u8], number: usize) -> &[u8] {
    let size = page_size(bytes);
    &bytes[(number - 1) * size..number * size]
}

/// The free pages that carry no bookkeeping data.
fn freelist_leaves(bytes: &[u8]) -> Vec<usize> {
    let mut result = Vec::new();
    let mut trunk = field(bytes, 32);
    while trunk != 0 {
        let list = page(bytes, trunk);
        let count = field(list, 4);
        assert!(count <= page_size(bytes) / 4 - 2);
        result.extend((0..count).map(|i| field(list, 8 + 4 * i)));
        trunk = field(list, 0);
    }
    result
}

fn read_bytes(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap()
}

fn setting(db: &mut Database, sql: &str, expected: i64) {
    let got = db.query(sql).unwrap();
    assert_eq!(got.columns, ["secure_delete"]);
    assert_eq!(got.rows, [[Value::Integer(expected)]]);
}

fn insert(db: &mut Database, id: i64, value: &str) {
    db.execute_with(
        "INSERT INTO t VALUES (?, ?)",
        &[Value::Integer(id), Value::Text(value.into())],
    )
    .unwrap();
}

fn rows(db: &mut Database) -> Vec<Vec<Value>> {
    db.query("SELECT id, a FROM t ORDER BY id").unwrap().rows
}

fn integrity(path: &Path) {
    assert_eq!(
        reference::query(path, "PRAGMA integrity_check;").unwrap(),
        [[Val::Text("ok".into())]]
    );
}

#[test]
fn setting_is_local_to_one_connection() {
    let dir = TempDir::new("secure-delete-setting");
    let path = dir.file("a.db");
    let mut a = Database::open(&path).unwrap();
    a.query("CREATE TABLE t(id INTEGER PRIMARY KEY, a)")
        .unwrap();
    let before = read_bytes(&path);
    let mut b = Database::open(&path).unwrap();
    setting(&mut a, "PRAGMA secure_delete", 0);
    for sql in [
        "PRAGMA secure_delete = ON",
        "pragma SECURE_DELETE(1)",
        "PRAGMA secure_delete = 'yes'",
        "PRAGMA secure_delete = TRUE",
    ] {
        setting(&mut a, sql, 1);
        setting(&mut a, "PRAGMA secure_delete", 1);
    }
    setting(&mut b, "PRAGMA secure_delete", 0);
    for sql in [
        "PRAGMA secure_delete = OFF",
        "PRAGMA secure_delete(0)",
        "PRAGMA secure_delete = 'no'",
        "PRAGMA secure_delete = FALSE",
    ] {
        setting(&mut a, sql, 0);
    }
    a.query("BEGIN").unwrap();
    setting(&mut a, "PRAGMA secure_delete = ON", 1);
    a.query("ROLLBACK").unwrap();
    setting(&mut a, "PRAGMA secure_delete", 1);
    let error = a.query("PRAGMA secure_delete=FAST").unwrap_err();
    assert!(matches!(error, rsqlite::Error::Unsupported(_)));
    setting(&mut a, "PRAGMA secure_delete", 1);
    let error = a.query("PRAGMA secure_delete=unknown").unwrap_err();
    assert!(matches!(error, rsqlite::Error::Unsupported(_)));
    setting(&mut a, "PRAGMA secure_delete", 1);
    assert_eq!(read_bytes(&path), before);
    a.query("VACUUM").unwrap();
    setting(&mut a, "PRAGMA secure_delete", 1);
    drop(a);
    drop(b);
    setting(
        &mut Database::open(&path).unwrap(),
        "PRAGMA secure_delete",
        0,
    );
    assert_eq!(
        reference::query(
            &path,
            "PRAGMA secure_delete=ON; PRAGMA secure_delete; PRAGMA secure_delete=OFF; PRAGMA secure_delete;"
        ).unwrap(),
        [[Val::Int(1)], [Val::Int(1)], [Val::Int(0)], [Val::Int(0)]]
    );
}

#[test]
fn short_text_is_scrubbed_on_update_and_delete() {
    let dir = TempDir::new("secure-delete-short");
    let path = dir.file("a.db");
    let mut db = Database::open(&path).unwrap();
    db.query("CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT)")
        .unwrap();
    setting(&mut db, "PRAGMA secure_delete=ON", 1);
    insert(&mut db, 1, OLD);
    insert(&mut db, 2, "keep");
    assert!(has(&read_bytes(&path), OLD));
    db.query_with(
        "UPDATE t SET a = ? WHERE id = 1",
        &[Value::Text(NEW.into())],
    )
    .unwrap();
    let updated = read_bytes(&path);
    assert!(!has(&updated, OLD));
    assert!(has(&updated, NEW));
    db.query(DELETE).unwrap();
    let deleted = read_bytes(&path);
    assert!(!has(&deleted, NEW));
    assert!(has(&deleted, "keep"));
    assert_eq!(
        rows(&mut db),
        [[Value::Integer(2), Value::Text("keep".into())]]
    );
    drop(db);
    integrity(&path);
}

#[test]
fn long_text_and_its_index_are_scrubbed_and_pages_are_reused() {
    for change in [UPDATE, DELETE] {
        let dir = TempDir::new("secure-delete-overflow-index");
        let path = dir.file("a.db");
        let mut db = Database::open(&path).unwrap();
        db.query("CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT); CREATE INDEX i ON t(a)")
            .unwrap();
        // Long text crosses several page boundaries in both trees.
        let old = OLD.repeat(1100);
        insert(&mut db, 1, &old);
        insert(&mut db, 2, "keep");
        let before = read_bytes(&path);
        let marked = marked_pages(&before, OLD);
        assert!(marked.len() >= 4, "{marked:?}");
        let roots = db
            .query("SELECT rootpage FROM sqlite_schema ORDER BY name")
            .unwrap()
            .rows;
        assert_eq!(roots.len(), 2);
        for root in roots {
            let Value::Integer(number) = root[0] else {
                panic!("invalid root page: {root:?}");
            };
            assert!(has(page(&before, number as usize), OLD));
        }
        setting(&mut db, "PRAGMA secure_delete=ON", 1);
        db.query(change).unwrap();
        let after = read_bytes(&path);
        assert!(
            !has(&after, OLD),
            "{change}: old text in pages {:?}",
            marked_pages(&after, OLD)
        );
        assert_eq!(after.len(), before.len());
        let mut scrubbed = 0;
        for number in freelist_leaves(&after) {
            if marked.contains(&number) {
                assert!(page(&after, number).iter().all(|byte| *byte == 0));
                scrubbed += 1;
            }
        }
        assert!(scrubbed >= 2);
        let want = if change == UPDATE {
            vec![
                vec![Value::Integer(1), Value::Text("changed".into())],
                vec![Value::Integer(2), Value::Text("keep".into())],
            ]
        } else {
            vec![vec![Value::Integer(2), Value::Text("keep".into())]]
        };
        assert_eq!(rows(&mut db), want);
        assert!(db
            .query_with("SELECT id FROM t WHERE a = ?", &[Value::Text(old)])
            .unwrap()
            .rows
            .is_empty());
        drop(db);

        let mut db = Database::open(&path).unwrap();
        assert_eq!(rows(&mut db), want);
        setting(&mut db, "PRAGMA secure_delete", 0);
        let new = NEW.repeat(1100);
        insert(&mut db, 3, &new);
        let reused = read_bytes(&path);
        assert_eq!(reused.len(), before.len());
        assert!(field(&reused, 36) < field(&after, 36));
        assert!(!has(&reused, OLD));
        assert!(marked_pages(&reused, NEW).len() >= 4);
        assert_eq!(
            db.query_with("SELECT id FROM t WHERE a = ?", &[Value::Text(new)])
                .unwrap()
                .rows,
            [[Value::Integer(3)]]
        );
        drop(db);
        integrity(&path);
    }
}

#[test]
fn long_text_is_left_on_free_pages_with_the_setting_off() {
    let dir = TempDir::new("secure-delete-off");
    let path = dir.file("a.db");
    let mut db = Database::open(&path).unwrap();
    db.query("CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT)")
        .unwrap();
    insert(&mut db, 1, &OLD.repeat(1100));
    let before = read_bytes(&path);
    assert!(marked_pages(&before, OLD).len() >= 4);
    setting(&mut db, "PRAGMA secure_delete=OFF", 0);
    db.query(DELETE).unwrap();
    let after = read_bytes(&path);
    assert!(freelist_leaves(&after)
        .iter()
        .any(|number| has(page(&after, *number), OLD)));
    assert_eq!(rows(&mut db), Vec::<Vec<Value>>::new());
    drop(db);
    integrity(&path);
}

#[test]
fn rollback_restores_the_old_data_and_commit_scrubs_it() {
    let dir = TempDir::new("secure-delete-rollback");
    let path = dir.file("a.db");
    let mut db = Database::open(&path).unwrap();
    db.query("CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT); CREATE INDEX i ON t(a)")
        .unwrap();
    let text = OLD.repeat(1100);
    insert(&mut db, 1, &text);
    let before = read_bytes(&path);
    assert!(marked_pages(&before, OLD).len() >= 4);
    setting(&mut db, "PRAGMA secure_delete=ON", 1);
    for change in [UPDATE, DELETE] {
        db.query("BEGIN").unwrap();
        db.query(change).unwrap();
        assert_ne!(
            rows(&mut db),
            [[Value::Integer(1), Value::Text(text.clone())]]
        );
        db.query("ROLLBACK").unwrap();
        assert_eq!(
            rows(&mut db),
            [[Value::Integer(1), Value::Text(text.clone())]]
        );
        assert_eq!(read_bytes(&path), before);
        setting(&mut db, "PRAGMA secure_delete", 1);
    }
    db.query("BEGIN; DELETE FROM t WHERE id=1; COMMIT").unwrap();
    assert!(!has(&read_bytes(&path), OLD));
    drop(db);
    let mut db = Database::open(&path).unwrap();
    assert!(rows(&mut db).is_empty());
    setting(&mut db, "PRAGMA secure_delete", 0);
    drop(db);
    integrity(&path);
}

#[test]
fn wal_checkpoint_scrubs_the_main_file() {
    let dir = TempDir::new("secure-delete-wal");
    let path = dir.file("a.db");
    let mut db = Database::open(&path).unwrap();
    setting(&mut db, "PRAGMA secure_delete=ON", 1);
    db.query("PRAGMA journal_mode=WAL; CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT)")
        .unwrap();
    setting(&mut db, "PRAGMA secure_delete", 1);
    insert(&mut db, 1, &OLD.repeat(1100));
    assert_eq!(
        db.query("PRAGMA wal_checkpoint(TRUNCATE)").unwrap().rows[0][0],
        Value::Integer(0)
    );
    assert!(marked_pages(&read_bytes(&path), OLD).len() >= 4);
    setting(&mut db, "PRAGMA secure_delete=ON", 1);
    db.query(UPDATE).unwrap();
    assert_eq!(
        rows(&mut db),
        [[Value::Integer(1), Value::Text("changed".into())]]
    );
    // The committed WAL frames have not yet been copied into the database file.
    assert!(has(&read_bytes(&path), OLD));
    assert_eq!(
        db.query("PRAGMA wal_checkpoint(TRUNCATE)").unwrap().rows[0][0],
        Value::Integer(0)
    );
    assert!(!has(&read_bytes(&path), OLD));
    drop(db);
    integrity(&path);
}
