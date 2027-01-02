//! The rows that a rowid seek or an index finds for an equality in `WHERE`.

use std::cmp::Ordering;

use super::compare::{compare_values, convert_for_affinity};
use super::expr::ROWID_NAMES;
use super::select::Rows;
use super::table::Table;
use crate::btree::{IndexCursor, TableCursor};
use crate::error::{Error, Result};
use crate::format::{decode_record, TextEncoding};
use crate::sql::{Affinity, CompareOp, Expr};
use crate::storage::Pager;
use crate::value::Value;

/// How a lookup finds matching rows of a table.
#[derive(Clone, Copy, Debug)]
pub(super) enum LookupPlan {
    Rowid,
    Index { root_page: u32, affinity: Affinity },
}

/// The key that an equality term names: the rowid, or a column of the table.
enum Target {
    Rowid,
    Column(usize),
}

/// The rows of `table` that `plan` finds for equality with `key`.
///
/// For `LookupPlan::Index`, rows come in index order (matching SQLite). A
/// `NULL` key returns no rows without touching the index.
pub(super) fn lookup_rows(
    pager: &mut Pager,
    table: &Table,
    plan: LookupPlan,
    key: Value,
) -> Result<Rows> {
    match plan {
        LookupPlan::Rowid => {
            let Some(rowid) = exact_rowid(key) else {
                return Ok(Vec::new());
            };
            Ok(fetch_row(pager, table, rowid)?.into_iter().collect())
        }
        LookupPlan::Index {
            root_page,
            affinity,
        } => {
            if matches!(key, Value::Null) {
                return Ok(Vec::new());
            }
            let affinities = [affinity];
            let probe = [key];
            let mut cursor = IndexCursor::new(root_page);
            cursor.seek(pager, &probe, &affinities)?;
            let mut rowids = Vec::new();
            while let Some(rowid) = cursor.next_entry_matching(pager, &probe, &affinities)? {
                rowids.push(rowid);
            }
            let mut rows = Vec::with_capacity(rowids.len());
            for rowid in rowids {
                let Some(row) = fetch_row(pager, table, rowid)? else {
                    return Err(Error::Corrupt(format!(
                        "index entry for row {rowid} has no row in the table"
                    )));
                };
                rows.push(row);
            }
            Ok(rows)
        }
    }
}

/// The rows that a rowid seek or an index of `table` finds for an equality
/// `column = literal` of `where_clause`, where `column` is the rowid (or its
/// `INTEGER PRIMARY KEY` alias) or the first column of the index. `None` when
/// no such equality exists, and the caller reads every row. In a database
/// whose text encoding is not UTF-8, only rowid seeks are used because
/// `IndexCursor` decodes and compares index keys as UTF-8.
///
/// The other terms of `WHERE` stay in the filter of the query, which runs on
/// each row returned here. So the rows returned must hold every row that can
/// pass the whole `WHERE`; the ones that fail the other terms are dropped later.
pub(super) fn index_rows(
    pager: &mut Pager,
    table: &Table,
    where_clause: Option<&Expr>,
) -> Result<Option<Rows>> {
    let Some(expr) = where_clause else {
        return Ok(None);
    };
    let mut terms = Vec::new();
    terms_of(expr, &mut terms);
    // Prefer a rowid equality over an index equality: a rowid seek reads one
    // path of the table tree and at most one row.
    let is_utf8 = pager.header().text_encoding == TextEncoding::Utf8;
    let mut found_index = None;
    for term in terms {
        let Some((target, literal)) = key_term(term, table) else {
            continue;
        };
        match target {
            Target::Rowid => {
                return Ok(Some(lookup_rows(pager, table, LookupPlan::Rowid, literal)?));
            }
            Target::Column(position)
                if is_utf8 && found_index.is_none() && !matches!(literal, Value::Null) =>
            {
                if let Some(index) = table
                    .indexes
                    .iter()
                    .find(|index| index.columns.first() == Some(&position))
                {
                    let plan = LookupPlan::Index {
                        root_page: index.root_page,
                        affinity: table.columns[position].affinity,
                    };
                    found_index = Some((plan, literal));
                }
            }
            Target::Column(_) => {}
        }
    }
    let Some((plan, literal)) = found_index else {
        return Ok(None);
    };
    Ok(Some(lookup_rows(pager, table, plan, literal)?))
}

/// The row of `table` with `rowid`, or `None` when the table has no such row.
fn fetch_row(pager: &mut Pager, table: &Table, rowid: i64) -> Result<Option<(i64, Vec<Value>)>> {
    let mut cursor = TableCursor::new(table.root_page);
    cursor.seek(pager, rowid)?;
    let Some(payload) = cursor.next_row_at(pager, rowid)? else {
        return Ok(None);
    };
    let encoding = pager.header().text_encoding;
    let values = table.row(rowid, decode_record(&payload, encoding)?)?;
    Ok(Some((rowid, values)))
}

/// The one integer rowid that equals `value` with integer affinity, or `None`
/// when no integer equals it.
fn exact_rowid(value: Value) -> Option<i64> {
    let converted = convert_for_affinity(value, Affinity::Integer);
    match converted {
        Value::Integer(rowid) => Some(rowid),
        Value::Real(real)
            if (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&real) =>
        {
            let rowid = real as i64;
            (compare_values(&Value::Integer(rowid), &converted) == Ordering::Equal).then_some(rowid)
        }
        _ => None,
    }
}

/// The terms of an `AND` chain, in the order of the SQL text.
fn terms_of<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    match expr {
        Expr::And(left, right) => {
            terms_of(left, out);
            terms_of(right, out);
        }
        other => out.push(other),
    }
}

/// The value of a literal. A value of a trigger row or of a subquery has a
/// `+` before it: see `pseudo` and `subquery`.
pub(super) fn constant(expr: &Expr) -> Option<&Value> {
    match expr {
        Expr::Plus(inner) => constant(inner),
        Expr::Literal(value) => Some(value),
        _ => None,
    }
}

/// The target (rowid or column position) and the value of a term
/// `column = literal` (either order) of `table`. `None` for any other term
/// and for a column of another table.
fn key_term(term: &Expr, table: &Table) -> Option<(Target, Value)> {
    let Expr::Compare(CompareOp::Eq, left, right) = term else {
        return None;
    };
    let (qualifier, name, literal) = match (left.as_ref(), right.as_ref()) {
        (Expr::Column { table, name }, other) | (other, Expr::Column { table, name }) => {
            (table, name, constant(other)?)
        }
        _ => return None,
    };
    if let Some(qualifier) = qualifier {
        if !qualifier.eq_ignore_ascii_case(&table.name) {
            return None;
        }
    }
    let target = match table.column_index(name) {
        Some(position) if table.rowid_alias == Some(position) => Target::Rowid,
        Some(position) => Target::Column(position),
        None if table.has_rowid() && ROWID_NAMES.iter().any(|r| name.eq_ignore_ascii_case(r)) => {
            Target::Rowid
        }
        None => return None,
    };
    Some((target, literal.clone()))
}
