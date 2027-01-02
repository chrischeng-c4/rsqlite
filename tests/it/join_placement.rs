//! Property tests for join condition placement against SQLite 3.54.1
//! (issue #362).

use crate::random::Rng;
use crate::reference::{self, Sqlite3, TempDir, Val};
use rsqlite::Database;

fn make_term(rng: &mut Rng, src: usize, allow_abs: bool, after_left_join: bool) -> String {
    let col = format!("t{src}.v");
    let choices: &[usize] = if after_left_join {
        if allow_abs {
            &[0, 3, 4]
        } else {
            &[3, 4]
        }
    } else if allow_abs {
        &[0, 1, 2, 3, 4]
    } else {
        &[1, 2, 3, 4]
    };
    match *rng.pick(choices) {
        0 => format!("abs({col}) >= 0"),
        1 => format!("{col} > 0"),
        2 => format!("{col} > 2"),
        3 => format!("{col} IS NULL"),
        _ => format!("coalesce({col}, 0) < 3"),
    }
}

fn setup_tables(rng: &mut Rng, n_tables: usize, overflow: bool, with_index: bool) -> String {
    let vals: &[&str] = if overflow {
        &["1", "2", "3", "7", "NULL", "-9223372036854775808"]
    } else {
        &["1", "2", "3", "7", "NULL", "0"]
    };
    let mut sql = String::new();
    for i in 0..n_tables {
        sql.push_str(&format!(
            "CREATE TABLE t{i}(id INTEGER PRIMARY KEY, v INTEGER);"
        ));
        if with_index {
            sql.push_str(&format!("CREATE INDEX t{i}_vi ON t{i}(v, id);"));
        }
        let rows = rng.between(1, 3) as usize;
        for r in 1..=rows {
            let v = *rng.pick(vals);
            sql.push_str(&format!("INSERT INTO t{i} VALUES ({r}, {v});"));
        }
    }
    sql
}

fn build_query(rng: &mut Rng, n_tables: usize, allow_abs: bool) -> String {
    let mut is_left = vec![false; n_tables];
    let mut select_list = String::new();
    for i in 0..n_tables {
        if i > 0 {
            select_list.push_str(", ");
        }
        select_list.push_str(&format!("t{i}.id"));
    }
    let mut sql = format!("SELECT {select_list} FROM t0");
    for i in 1..n_tables {
        let left = rng.chance(40);
        is_left[i] = left;
        sql.push_str(if left { " LEFT JOIN " } else { " CROSS JOIN " });
        sql.push_str(&format!("t{i}"));

        let mut on_terms: Vec<String> = Vec::new();
        // In most joins add a key `ti.id = tj.v`, where `tj` is not the right side of a LEFT JOIN.
        let key_sources: Vec<usize> = (0..i).filter(|&j| !is_left[j]).collect();
        if !key_sources.is_empty() && rng.chance(75) {
            let j = *rng.pick(&key_sources);
            on_terms.push(format!("t{i}.id = t{j}.v"));
        }
        let extra = rng.below(3);
        for _ in 0..extra {
            if on_terms.len() >= 2 {
                break;
            }
            let src = rng.below(i + 1);
            // Issue #362 acceptance rule for error testing: `abs` only in WHERE
            // and in the ON of a cross join, on a table before the one of that ON.
            let term_abs = allow_abs && !left && src < i;
            let after_lj = is_left[src] && src < i;
            on_terms.push(make_term(rng, src, term_abs, after_lj));
        }
        if !on_terms.is_empty() {
            // Shuffle order of key vs other term occasionally.
            if on_terms.len() == 2 && rng.chance(50) {
                on_terms.swap(0, 1);
            }
            sql.push_str(" ON ");
            sql.push_str(&on_terms.join(" AND "));
        } else if left {
            sql.push_str(" ON 1");
        }
    }
    let w_count = rng.below(3);
    if w_count > 0 {
        let mut where_terms = Vec::with_capacity(w_count);
        for _ in 0..w_count {
            let src = rng.below(n_tables);
            let after_lj = is_left[src];
            where_terms.push(make_term(rng, src, allow_abs, after_lj));
        }
        sql.push_str(" WHERE ");
        sql.push_str(&where_terms.join(" AND "));
    }
    sql
}

/// Parse the output of `Sqlite3::run` in `.mode quote` format.
fn parse_quote_rows(out: &str) -> Result<Vec<Vec<Val>>, String> {
    if out.contains("Error:") || out.contains("Runtime error") {
        return Err(out.trim().to_string());
    }
    if out.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut rows = Vec::new();
    for line in out.lines() {
        if line.is_empty() {
            continue;
        }
        let mut row = Vec::new();
        for field in line.split(',') {
            row.push(match field {
                "NULL" => Val::Null,
                other => Val::Int(other.parse::<i64>().map_err(|e| format!("{other}: {e}"))?),
            });
        }
        rows.push(row);
    }
    Ok(rows)
}

fn run_batch(
    name: &str,
    seed: u64,
    db_count: usize,
    queries_per_db: usize,
    allow_abs: bool,
    with_index: bool,
    check_order: bool,
) {
    let mut rng = Rng::from_seed(seed);
    let mut checked = 0usize;
    let mut errors = 0usize;
    for d in 0..db_count {
        let dir = TempDir::new(&format!("join-place-prop-{name}-{d}"));
        let db_path = dir.file("p.db");
        let n_tables = rng.between(2, 4) as usize;
        let setup = setup_tables(&mut rng, n_tables, allow_abs, with_index);
        reference::exec(&db_path, &setup).unwrap();

        let mut sqlite = Sqlite3::open(&db_path);
        let setup_out = sqlite.run(".mode quote");
        assert_eq!(setup_out, "");
        let mut db = Database::open(&db_path).unwrap();

        for q in 0..queries_per_db {
            let sql = build_query(&mut rng, n_tables, allow_abs);
            let ref_res = parse_quote_rows(&sqlite.run(&format!("{sql};")));
            let got_res = db.query(&sql).map(|r| {
                r.rows
                    .iter()
                    .map(|row| row.iter().map(reference::to_val).collect::<Vec<_>>())
                    .collect::<Vec<_>>()
            });
            match (got_res, ref_res) {
                (Ok(mut got), Ok(mut want)) => {
                    if !check_order {
                        let key = |row: &[Val]| {
                            row.iter()
                                .map(|v| match v {
                                    Val::Null => (0u8, 0i64),
                                    Val::Int(i) => (1u8, *i),
                                    _ => panic!("unexpected val {v:?}"),
                                })
                                .collect::<Vec<_>>()
                        };
                        got.sort_by_key(|r| key(r));
                        want.sort_by_key(|r| key(r));
                    }
                    assert_eq!(
                        got, want,
                        "{name} db={d} q={q} seed={seed}\nsql: {sql}\nsetup: {setup}"
                    );
                }
                (Err(_), Err(_)) => {
                    errors += 1;
                }
                (got, want) => {
                    panic!(
                        "{name} db={d} q={q} seed={seed}\nsql: {sql}\nsetup: {setup}\ngot: {got:?}\nwant: {want:?}"
                    );
                }
            }
            checked += 1;
        }
    }
    assert!(checked >= 1000, "expected >= 1000 queries, got {checked}");
    if allow_abs {
        assert!(errors > 0, "expected some overflow errors in {name}");
    }
}

#[test]
fn join_placement_no_error_matches_rows_and_order() {
    run_batch("noerr", 362_001, 24, 50, false, false, true);
}

#[test]
fn join_placement_abs_error_matches_reference() {
    run_batch("abserr", 362_002, 24, 50, true, false, true);
}

#[test]
fn join_placement_with_v_id_index_matches_rows() {
    run_batch("indexed", 362_003, 24, 50, false, true, false);
}
