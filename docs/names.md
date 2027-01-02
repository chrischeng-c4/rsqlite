# How a name finds its value

This document describes how `rsqlite` resolves an expression name against
tables, result column aliases, outer queries, and the keywords `TRUE` and
`FALSE`. Each rule names the test that checks it.

## Search order for a name with no table

| Place | Order of the search |
| --- | --- |
| `WHERE`, `ON`, `HAVING`, and an expression in `GROUP BY` or `ORDER BY` | 1. A column of the query, including `rowid`, `oid`, and `_rowid_`. 2. An alias of the result list. 3. A column of an outer query. |
| `GROUP BY` with only a name | Same order: a column or rowid name wins over an alias. |
| `ORDER BY` with only a name | An alias of the result list wins over a column or rowid name. |
| The result list | No alias is in scope: `SELECT a + 1 AS n, n FROM t` gives `no such column: n`. |

Tests:
- `WHERE`, `ON`, `HAVING`, and `ORDER BY` expressions (column and rowid win over
  alias): `alias::aliases_in_where_on_and_order_by_expressions_match_the_reference`,
  `alias::rowid_names_and_inner_aliases_follow_reference_resolution_order`.
- `WHERE` and `ON` with an inner alias and an outer column of the same name
  (inner alias wins over outer column):
  `alias::rowid_names_and_inner_aliases_follow_reference_resolution_order`.
- Inner column wins over outer column:
  `subquery_correlated::the_innermost_name_wins_and_the_rowid_of_an_outer_table`.
- `GROUP BY` with only a name (column and rowid win over alias):
  `group_by::group_by_alias_and_column`,
  `rare_expr::name_resolution_edge_cases_match_docs`.
- `ORDER BY` with only a name (alias wins over column and rowid):
  `alias::aliases_in_where_on_and_order_by_expressions_match_the_reference`,
  `alias::rowid_names_and_inner_aliases_follow_reference_resolution_order`.
- No alias in the result list: `rare_expr::name_resolution_edge_cases_match_docs`.

## Rules for aliases

- **Duplicate aliases.** When two result columns have the same alias, the first
  one wins. Test:
  `alias::aliases_in_where_on_and_order_by_expressions_match_the_reference`.
- **Qualified names.** A name with a table qualifier (such as `t.n`) is never an
  alias. Test: `rare_expr::name_resolution_edge_cases_match_docs`.
- **Ambiguous rowid names.** Across two or more tables, `rowid` is ambiguous and
  does not fall back to an alias. Test:
  `alias::rowid_names_and_inner_aliases_follow_reference_resolution_order`.
- **Aggregate behind an alias.** Using an alias of an aggregate in `WHERE` or
  `ON` gives a `misuse of aggregate` error. In `ORDER BY`, an expression that
  wraps a folded aggregate (such as `ORDER BY (count(*) OR 1) + 1`) does not
  turn the query into a one-row aggregate query. Tests:
  `alias::aliases_in_where_on_and_order_by_expressions_match_the_reference`,
  `rare_expr::order_by_folded_aggregate_inside_expression_keeps_all_rows`.
- **Alias expansion places.** Aliases expand inside expressions in `WHERE`,
  `ON`, `HAVING`, `GROUP BY`, and `ORDER BY`, including the left operand of
  `[NOT] IN (SELECT ...)` and aggregate arguments and separators. Subquery
  interiors are not expanded. Test:
  `alias::alias_expands_inside_in_select_and_aggregate_arguments`.
- **Lookup planning.** Aliases expand before the query binds expressions and
  chooses lookups. So `WHERE n = 1` can use a rowid seek or an index, and a join
  condition `ON t.k = n` uses the same index lookup and short-circuit rules as
  its underlying expression. Tests:
  `alias::alias_in_single_table_where_uses_rowid_and_index_lookup`,
  `alias::alias_as_join_key_preserves_index_order_and_short_circuits_errors`.
- **Text literal aliases.** Result columns accept a text literal alias with or
  without `AS` (for example `SELECT 1 'x'`). Test:
  `alias::in_tail_between_low_bound_and_text_literal_alias_match_the_reference`.
- **Not supported.** An alias of an outer query inside a subquery gives
  `no such column: n`. Test:
  `rare_expr::name_resolution_edge_cases_match_docs`.

## `TRUE` and `FALSE`

The parser represents unquoted `TRUE` and `FALSE` as `Expr::Bool(bool)`, not as
integer literals.

- When a column named `true` or `false` exists in scope (including an outer
  table column), the column wins over the constant. When two tables both have
  a column named `true`, the name is ambiguous. Test:
  `rare_expr::columns_named_true_and_false_win_over_constants`.
- When no such column exists, `TRUE` evaluates to `1` and `FALSE` evaluates to
  `0`. Because they are not integer literals, `ORDER BY TRUE`, `ORDER BY FALSE`,
  `GROUP BY TRUE`, and `GROUP BY FALSE` treat them as constants rather than
  result column positions. Test:
  `rare_expr::true_and_false_in_order_by_and_group_by_match_the_reference`.
- Quoted `[true]` and qualified `s.true` stay column names and do not fall back
  to `1`. Test: `rare_expr::columns_named_true_and_false_win_over_constants`.
- `DEFAULT true` and `DEFAULT false` store `1` and `0`. Test:
  `rare_expr::columns_named_true_and_false_win_over_constants`.
