# When a rowid or an index is used

This document describes when `rsqlite` uses a table B-tree rowid seek or a
secondary index lookup, and the reasons for each rule. Each rule names the test
that checks it.

## Statements that use a lookup

- **One table.** `SELECT`, `UPDATE`, `DELETE`, and trigger bodies use a lookup
  for `WHERE rowid = literal` (also with `oid`, `_rowid_`, or an
  `INTEGER PRIMARY KEY` column alias, including `NULL`). They also use an
  index for `WHERE col = literal` (or such a term inside `AND`) with a non-NULL
  literal on the first column of an index, when the database uses UTF-8. A rowid
  equality is preferred over an index equality. Unquoted `TRUE` and `FALSE`
  count as constant `1` and `0` when the table has no real column with that
  name. Tests:
  `lookup::select_update_and_delete_read_one_path_on_20000_rows`,
  `lookup::trigger_bodies_match_the_reference`,
  `exec::tests_lookup::a_trigger_body_uses_rowid_and_index_lookup`,
  `rare_expr::bool_constant_uses_rowid_and_index_lookup`.
- **Joins.** The inner side of an inner, cross, comma, or left join uses the
  same rowid seek or index lookup for an equality `col = expr` in `ON`, or in
  `WHERE` for inner, cross, and comma joins. `RIGHT JOIN` and `FULL JOIN` do
  not use lookups and read the whole table. Tests:
  `join_lookup::join_inner_rowid_lookup_reads_at_most_tree_depth`,
  `join_lookup::join_kinds_types_aliases_and_affinities_match_the_reference`.
- **Aliases.** Aliases expand before lookup planning, so single-table and join
  lookups work through aliases too. See [names.md](names.md). Tests:
  `alias::alias_in_single_table_where_uses_rowid_and_index_lookup`,
  `alias::alias_as_join_key_preserves_index_order_and_short_circuits_errors`.

## Safety rule for joins

`choose_lookup` uses one shared predicate, `is_safe_bound`, for both lookup keys
and guard conditions:

- The lookup key must read only outer sources strictly before the inner table
  (or none) and must contain only infallible operations (or a simple scalar
  subquery with no `FROM`, `WITH`, `WHERE`, `GROUP BY`, `HAVING`, or
  `ORDER BY`).
- No earlier term in `ON` or `WHERE` may be able to error or run `RAISE`.
- For a `WHERE` lookup on an intermediate table, no later join's `ON` clause
  may be able to error or run `RAISE`.

Reason: a key that finds no row would stop the nested loop before the fallible
condition runs, so a trigger could let a write pass that it must stop, or a
query could return rows instead of an error.

Tests:
- `join_lookup::join_keeps_earlier_raise_and_errors_when_key_missing`.
- `join_lookup::join_short_circuits_before_fallible_key_expression`.
- `join_lookup::join_where_lookup_does_not_skip_later_on_error`.
- `join_lookup::join_safe_scalar_subquery_before_key_keeps_index_order`.

### Known difference: error in a later `LEFT JOIN`'s `ON`

For this query:

```sql
SELECT count(*) FROM z CROSS JOIN p LEFT JOIN p AS q ON abs(z.x) > 0 WHERE p.id = z.x;
```

with `z.x = -9223372036854775808` and `p.id = 2`, SQLite 3.54.1 returns `0`.
`rsqlite` falls back to scanning `p` and reports `integer overflow`. When the
last join is a `CROSS JOIN`, both programs report `integer overflow`. `rsqlite`
checks every later join's `ON` clause so an error or `RAISE` in a later `ON` is
not skipped. Tests:
`rare_expr::known_differences_documented_in_readme_stay_as_described`,
`join_lookup::join_where_lookup_does_not_skip_later_on_error`.

## Order of the rows

- **`SELECT` and trigger `SELECT`.** An index lookup keeps the order of the
  index, as SQLite 3.54.1 does. Tests:
  `lookup::composite_index_select_and_trigger_keep_index_order`,
  `join_lookup::composite_index_join_matches_index_order_of_reference`.
- **`UPDATE` and `DELETE`.** `matching` collects all matching rowids and sorts
  them by rowid before the first change. Reason: with an index on `(k, b)`,
  `UPDATE t SET id = id + 1 WHERE k = 5` succeeded in index order where SQLite
  3.54.1 gives a `UNIQUE` error. Test:
  `lookup::composite_index_preserves_rowid_order_on_write`.

## Missing keys and overflow pages

A lookup for a key that is not in the table or index stops at the end of the
target leaf page. It reads only the root-to-leaf path and does not read
overflow pages of the next row or right sibling pages. A `NULL` key on a rowid
or index lookup reads no inner table or index pages. Tests:
- `lookup::missing_rowid_before_overflow_row_reads_only_tree_path`.
- `lookup::missing_rowid_at_end_of_leaf_reads_only_tree_path`.
- `join_lookup::join_composite_index_missing_key_reads_only_index_path`.
- `join_lookup::join_composite_index_missing_key_skips_next_row_overflow`.
- `join_lookup::join_missing_rowid_at_leaf_end_does_not_read_sibling`.

## UTF-16 databases

When the database text encoding is not UTF-8 (`UTF-16le` or `UTF-16be`),
`rsqlite` uses no secondary or automatic index in either single-table queries or
joins and reads the table instead. Lookups by rowid stay enabled.

Reason: SQLite orders an index in a UTF-16 database by UTF-16 bytes, while
`IndexCursor` decodes and compares index keys as UTF-8. Binary search in that
index would go the wrong way or fail with `database disk image is malformed`.

Tests:
- `lookup::utf16_index_lookups_match_the_reference`.
- `lookup::utf16_rowid_lookup_still_reads_one_path`.
- `join_lookup::join_on_utf16_text_index_matches_the_reference`.

## Measurements

All measurements below ran on macOS arm64 on 2027-01-02 with release builds,
taking the best of 3 runs (seconds, including process startup). The reference
is the pinned SQLite 3.54.1 binary from `scripts/fetch-sqlite3.sh`.

### Single-table lookups (#343)

Table `t(id INTEGER PRIMARY KEY, k INTEGER, a INTEGER)` with
`CREATE INDEX t_k ON t(k)`.

| Statement | 5k rows (before -> after) | 20k rows (before -> after) | 100k rows (before -> after) | SQLite 3.54.1 (100k) |
| --- | --- | --- | --- | --- |
| `SELECT a FROM t WHERE id = 77` | 0.0043 -> 0.0035 | 0.0064 -> 0.0032 | 0.0176 -> 0.0037 | 0.0049 |
| `SELECT a FROM t WHERE k = 77` | 0.0033 -> 0.0036 | 0.0034 -> 0.0039 | 0.0033 -> 0.0036 | 0.0053 |
| `UPDATE t SET a = 5 WHERE id = 77` | 0.0182 -> 0.0229 | 0.0198 -> 0.0167 | 0.0336 -> 0.0250 | 0.0060 |
| `UPDATE t SET a = 5 WHERE k = 77` | 0.0180 -> 0.0187 | 0.0220 -> 0.0198 | 0.0311 -> 0.0218 | 0.0054 |
| `DELETE FROM t WHERE id = 77` | 0.0190 -> 0.0180 | 0.0210 -> 0.0188 | 0.0306 -> 0.0259 | 0.0057 |
| `DELETE FROM t WHERE k = 77` | 0.0200 -> 0.0240 | 0.0219 -> 0.0229 | 0.0337 -> 0.0257 | 0.0063 |
| 100 inserts (tx, trigger `UPDATE t SET a = a + 1 WHERE id = NEW.x`) | 0.1306 -> 0.0393 | 0.3313 -> 0.0422 | 1.2899 -> 0.0436 | 0.0063 |
| 100 inserts (autocommit, same trigger) | 1.7456 -> 2.0233 | 1.8553 -> 2.3655 | 6.0597 -> 2.2932 | 0.0438 |

Single `UPDATE`/`DELETE` and autocommit insert times are dominated by journal
and directory syncs on macOS, but stay flat with respect to table size.

### Join inner-side lookups (#354)

Tables `p(id INTEGER PRIMARY KEY, k INTEGER, v INTEGER)` with
`CREATE INDEX p_k ON p(k)` and `c(id INTEGER PRIMARY KEY, p INTEGER)`.

| Statement | 1k rows (before -> after) | 4k rows (before -> after) | SQLite 3.54.1 (4k) |
| --- | --- | --- | --- |
| `SELECT count(*) FROM c JOIN p ON p.id = c.p` | 0.0269 -> 0.0162 | 0.3656 -> 0.0508 | 0.0053 |
| `SELECT count(*) FROM c JOIN p ON p.k = c.p` | 0.0298 -> 0.0274 | 0.5006 -> 0.0988 | 0.0057 |
| `SELECT count(*) FROM c, p WHERE p.id = c.p` | 0.0333 -> 0.0159 | 0.3932 -> 0.0490 | 0.0051 |
| `SELECT count(*) FROM c LEFT JOIN p ON p.id = c.p` | 0.0318 -> 0.0153 | 0.4222 -> 0.0495 | 0.0052 |
