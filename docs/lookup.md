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

The earlier known difference for a later `LEFT JOIN`'s `ON` error with a
`WHERE` lookup on an intermediate table (for example
`SELECT count(*) FROM z CROSS JOIN p LEFT JOIN p AS q ON abs(z.x) > 0 WHERE p.id = z.x`)
is resolved: `p.id = z.x` now runs on `p` before entering `q`, so both
`rsqlite` and SQLite 3.54.1 return `0`. Tests:
`rare_expr::known_differences_documented_in_readme_stay_as_described`,
`join_lookup::join_where_lookup_does_not_skip_later_on_error`.

## When a join runs its conditions

When a `FROM` clause has two or more sources and no `RIGHT JOIN` or
`FULL JOIN`, `rsqlite` places each condition term at the earliest table where
all of its columns are known (and loads right-side tables without a lookup
lazily, once, on the first row that needs them):

1. A term of the top-level `AND` chain in `WHERE`, or in the `ON` of an inner
   or cross join, runs at the first table where all of its columns and rowids
   are known. This can be a table before the one of its `ON`.
2. At one table, the terms of `WHERE` run before the terms of `ON`, each in
   written order. When the table has a lookup, the key finds the row before
   these terms run. When no lookup is used (for example because an earlier
   term is refused by `is_safe_bound`, or because the database is UTF-16), safe
   rowid equalities and then safe index first-column equalities run ahead of
   the other terms of the table so non-matching rows are skipped before a later
   term can error or run `RAISE`.
3. A term in the `ON` of a `LEFT JOIN` stays at that table and runs inside its
   match loop, even when it reads only earlier tables.
4. A term of `WHERE`, or in the `ON` of a later inner or cross join, that reads
   the right side of a `LEFT JOIN` runs in that table's post-filter (`after`),
   after the NULL-padding decision is made, so it never turns a matched row
   into a NULL-padded row.
5. A term that reads no column or rowid runs once before the rows.

A `FROM` with a `RIGHT JOIN` or `FULL JOIN` keeps the previous placement of
its conditions because its unmatched right-side rows with NULLs are emitted at
the end.

To place a term that contains a correlated subquery without running the
subquery or reading extra pages, `outer::outer_reads` inspects the names
against the already-read schema and active `WITH` clauses (handling nested
subqueries, `WITH`, subqueries in `FROM`, views, result column aliases,
`rowid`, and unquoted `TRUE`/`FALSE`).

`is_safe_bound` and the rule in `choose_lookup` that an unsafe term stops a
lookup stay until the follow-up issue (#364).

Tests:
- Page counts (`c.s = 'none'` reads no page of `p`; `c.id = 5` reads `p` once):
  `join_lookup::outer_filter_skips_or_reads_inner_table_once_on_20000_rows`.
- Outer term and correlated subquery run once per outer row:
  `exec::select::tests::outer_term_and_correlated_subquery_run_once_per_outer_row`.
- Rules 1 to 5 and rule 4 with `JOIN`, `CROSS JOIN`, `WHERE`, and two
  `LEFT JOIN`s: `join_lookup::join_condition_placement_rules_match_the_reference`.
- Un-looked-up safe key equality runs before other table terms (UTF-8,
  UTF-16le, UTF-16be):
  `join_lookup::unindexed_or_unsafe_key_equality_runs_before_other_table_terms`.
- `RAISE` in a trigger on an outer term:
  `join_lookup::outer_term_raise_stops_same_writes_as_reference`.
- `outer_reads` unit tests and comparison against real runs for each subquery
  in `src/exec/subquery.rs`:
  `exec::outer::tests::finds_outer_reads_for_each_supported_form`,
  `exec::outer::tests::outer_reads_matches_actual_run_for_every_subquery_in_subquery_tests`.

### Property test range and seeds

`tests/it/join_placement.rs` checks 1200 queries per test (3600 total) against
SQLite 3.54.1:

- 2 to 4 tables `(id INTEGER PRIMARY KEY, v INTEGER)` with 1 to 3 rows per
  table and values `1`, `2`, `3`, `7`, `NULL`, and `0` (or
  `-9223372036854775808` in the error test);
- `CROSS JOIN` and `LEFT JOIN` in written order, up to two terms in each `ON`
  and in `WHERE`, usually with a key `ti.id = tj.v` where `tj` is not the right
  side of a `LEFT JOIN`;
- terms `abs(v) >= 0`, `v > 0`, `v > 2`, `v IS NULL`, and
  `coalesce(v, 0) < 3` (only `abs`, `IS NULL`, or `coalesce` when reading a
  `LEFT JOIN` right side from outside its `ON`).

Fixed seeds (xorshift64 in `tests/it/random.rs`):
- `362001`: `join_placement::join_placement_no_error_matches_rows_and_order`
  (rows and order equal).
- `362002`: `join_placement::join_placement_abs_error_matches_reference`
  (`abs` only in `WHERE` and in cross join `ON` on an earlier table; rows,
  order, and errors equal).
- `362003`: `join_placement::join_placement_with_v_id_index_matches_rows`
  (index on `(v, id)` in each table; rows equal, order not compared).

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

### Join condition placement (#362)

Measured on macOS arm64 on 2027-01-03 with release builds, interleaved
before/after, best of 5 runs (seconds, including process startup). CPU idle was
57% before and 35% after (busy machine, so compare within the same run).
Tables `c` and `p` have 3000 rows each; `p.id` is `INTEGER PRIMARY KEY` with
index `p(k)`.

| Statement | Before | After | SQLite 3.54.1 | After / row 1 |
| --- | --- | --- | --- | --- |
| `... WHERE c.s = 'open' AND p.id = c.p` | 0.0380 | 0.0079 | 0.0053 | 1.00x |
| `... WHERE c.s = 'none'` | 0.6039 | 0.0044 | 0.0050 | 0.56x |
| `... WHERE c.id = 5` | 0.2325 | 0.0049 | 0.0051 | 0.62x |
| `... WHERE p.id + 0 = c.p AND c.id = 5` | 0.3457 | 0.0046 | 0.0053 | 0.59x |
| `SELECT count(*) FROM c JOIN p ON p.id = c.p` | 0.0375 | 0.0360 | 0.0059 | - |
| `SELECT count(*) FROM c JOIN p ON p.k = c.p` | 0.0745 | 0.0760 | 0.0061 | - |
| `SELECT count(*) FROM c, p WHERE p.id = c.p` | 0.0376 | 0.0382 | 0.0054 | - |
| `SELECT count(*) FROM c LEFT JOIN p ON p.id = c.p` | 0.0383 | 0.0377 | 0.0057 | - |
| `SELECT v FROM p WHERE id = 77` | 0.0032 | 0.0033 | 0.0050 | - |
| `SELECT v FROM p WHERE k = 77` | 0.0032 | 0.0034 | 0.0053 | - |
