//! Find which columns and rowids of the immediate outer query a subquery
//! reads, from the names alone, without running the subquery.
//!
//! Handles nested subqueries, `WITH` common table expressions (including
//! compounds and recursive CTEs), subqueries in `FROM`, views, result column
//! aliases, `rowid` aliases, and unquoted `TRUE`/`FALSE`.

use super::expr::{bool_name, has_column, resolve, resolve_bool_column, Bound};
use super::select::alias_expr;
use super::table::Table;
use super::view::parse_view;
use crate::error::Result;
use crate::schema::{ObjectKind, SchemaEntry};
use crate::sql::{
    Compound, Expr, Query, ResultColumn, SchemaName, Select, SubqueryTest, TableRef, With,
};
use std::collections::BTreeSet;
use std::rc::Rc;

/// One column or rowid of the immediate outer query that a subquery reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum OuterRead {
    /// Column index into the combined row of the outer query's `FROM` tables.
    Column(usize),
    /// Rowid of the outer query's table at this source index.
    Rowid(usize),
}

/// Find the columns and rowids of `outer_tables` that `select` reads, without
/// running `select` or reading pages. `schema` holds the database schema and
/// `outer_withs` are the `WITH` clauses visible where `select` appears.
pub(super) fn outer_reads(
    schema: &[SchemaEntry],
    select: &Select,
    outer_tables: &[Table],
    outer_withs: &[Rc<With>],
) -> Result<BTreeSet<OuterRead>> {
    let mut finder = Finder {
        schema,
        withs: outer_withs.to_vec(),
        running_ctes: Vec::new(),
        views: Vec::new(),
        outer_tables,
        reads: BTreeSet::new(),
    };
    let mut frames = Vec::new();
    finder.visit_select(select, &mut frames)?;
    Ok(finder.reads)
}

struct RunningCte {
    with: Rc<With>,
    index: usize,
    columns: Vec<String>,
}

struct Finder<'a> {
    schema: &'a [SchemaEntry],
    withs: Vec<Rc<With>>,
    running_ctes: Vec<RunningCte>,
    views: Vec<String>,
    outer_tables: &'a [Table],
    reads: BTreeSet<OuterRead>,
}

impl Finder<'_> {
    fn visit_select(&mut self, select: &Select, frames: &mut Vec<Vec<Table>>) -> Result<()> {
        self.with_scope(&select.with, |this| {
            let local_tables = this.open_from(select, frames)?;
            frames.push(local_tables);
            this.visit_clauses(select, frames);
            frames.pop();
            Ok(())
        })
    }

    fn visit_clauses(&mut self, select: &Select, frames: &mut Vec<Vec<Table>>) {
        for column in &select.columns {
            if let ResultColumn::Expr { expr, .. } = column {
                self.visit_expr(expr, select, frames, false);
            }
        }
        if let Some(from) = &select.from {
            for join in &from.joins {
                if let Some(on) = &join.on {
                    self.visit_expr(on, select, frames, true);
                }
            }
        }
        if let Some(where_clause) = &select.where_clause {
            self.visit_expr(where_clause, select, frames, true);
        }
        for term in &select.group_by {
            self.visit_expr(term, select, frames, true);
        }
        if let Some(having) = &select.having {
            self.visit_expr(having, select, frames, true);
        }
        for term in &select.order_by {
            self.visit_expr(&term.expr, select, frames, true);
        }
    }

    fn visit_query(&mut self, query: &Query, frames: &mut Vec<Vec<Table>>) -> Result<Vec<String>> {
        match query {
            Query::Select(select) => self.visit_query_select(select, frames),
            Query::Compound(compound) => self.visit_compound(compound, frames),
        }
    }

    fn visit_compound(
        &mut self,
        compound: &Compound,
        frames: &mut Vec<Vec<Table>>,
    ) -> Result<Vec<String>> {
        let names = self.visit_query_select(&compound.first, frames)?;
        for (_, part) in &compound.rest {
            self.visit_select(part, frames)?;
        }
        for term in &compound.order_by {
            self.visit_expr(&term.expr, &compound.first, frames, true);
        }
        Ok(names)
    }

    fn visit_query_select(
        &mut self,
        select: &Select,
        frames: &mut Vec<Vec<Table>>,
    ) -> Result<Vec<String>> {
        self.with_scope(&select.with, |this| {
            let local_tables = this.open_from(select, frames)?;
            let names = select_column_names(select, &local_tables);
            frames.push(local_tables);
            this.visit_clauses(select, frames);
            frames.pop();
            Ok(names)
        })
    }

    fn open_from(&mut self, select: &Select, frames: &mut Vec<Vec<Table>>) -> Result<Vec<Table>> {
        let mut tables = Vec::new();
        if let Some(from) = &select.from {
            let refs = std::iter::once(&from.first).chain(from.joins.iter().map(|j| &j.table));
            for table_ref in refs {
                let mut table = self.open_source(table_ref, frames)?;
                if let Some(alias) = &table_ref.alias {
                    table.name = alias.clone();
                }
                tables.push(table);
            }
        }
        Ok(tables)
    }

    fn open_source(&mut self, table_ref: &TableRef, frames: &mut Vec<Vec<Table>>) -> Result<Table> {
        if let Some(inner) = &table_ref.subquery {
            let names = self.visit_query_select(inner, frames)?;
            let affinities = vec![None; names.len()];
            return Ok(Table::view(&table_ref.name, &names, &affinities));
        }
        if let Some(table) = (table_ref.schema == SchemaName::Unspecified)
            .then(|| self.open_cte(table_ref, frames))
            .transpose()?
            .flatten()
        {
            return Ok(table);
        }
        let view = self.schema.iter().find(|entry| {
            entry.kind == ObjectKind::View && entry.name.eq_ignore_ascii_case(&table_ref.name)
        });
        if let Some(entry) = view.cloned() {
            return self.open_view(table_ref, &entry);
        }
        Table::find(self.schema, &table_ref.name)
    }

    fn open_cte(
        &mut self,
        table_ref: &TableRef,
        frames: &mut Vec<Vec<Table>>,
    ) -> Result<Option<Table>> {
        let Some((level, index)) = self
            .withs
            .iter()
            .enumerate()
            .rev()
            .find_map(|(level, with)| {
                with.tables
                    .iter()
                    .position(|table| table.name.eq_ignore_ascii_case(&table_ref.name))
                    .map(|index| (level, index))
            })
        else {
            return Ok(None);
        };
        let with = Rc::clone(&self.withs[level]);
        let cte = &with.tables[index];
        if let Some(running) = self
            .running_ctes
            .iter()
            .find(|r| Rc::ptr_eq(&r.with, &with) && r.index == index)
        {
            let affinities = vec![None; running.columns.len()];
            return Ok(Some(Table::view(
                &table_ref.name,
                &running.columns,
                &affinities,
            )));
        }
        // Compute anchor/initial column names before recursing so a recursive
        // reference sees the CTE's column names.
        let initial_columns = if !cte.columns.is_empty() {
            cte.columns.clone()
        } else {
            match &cte.query {
                Query::Select(select) => self.peek_columns(select, frames),
                Query::Compound(compound) => self.peek_columns(&compound.first, frames),
            }
        };
        let saved_withs = self.withs.split_off(level + 1);
        self.running_ctes.push(RunningCte {
            with: Rc::clone(&with),
            index,
            columns: initial_columns,
        });
        let query_cols = self.visit_query(&cte.query, frames);
        let running = self.running_ctes.pop();
        self.withs.extend(saved_withs);
        let names = if !cte.columns.is_empty() {
            cte.columns.clone()
        } else {
            query_cols.unwrap_or_else(|_| running.map(|r| r.columns).unwrap_or_default())
        };
        let affinities = vec![None; names.len()];
        Ok(Some(Table::view(&table_ref.name, &names, &affinities)))
    }

    /// Best-effort column list for a CTE before walking its body (used so a
    /// recursive reference can bind its own columns).
    fn peek_columns(&mut self, select: &Select, frames: &mut Vec<Vec<Table>>) -> Vec<String> {
        let mut names = Vec::new();
        for column in &select.columns {
            match column {
                ResultColumn::Expr { alias, text, expr } => {
                    if let Some(alias) = alias {
                        names.push(alias.clone());
                    } else if let Expr::Column { name, .. } = expr {
                        names.push(name.clone());
                    } else {
                        names.push(text.clone());
                    }
                }
                ResultColumn::Star => {
                    for table in self.open_from(select, frames).unwrap_or_default() {
                        names.extend(table.columns.iter().map(|c| c.name.clone()));
                    }
                }
            }
        }
        names
    }

    fn open_view(&mut self, table_ref: &TableRef, entry: &SchemaEntry) -> Result<Table> {
        if self
            .views
            .iter()
            .any(|name| name.eq_ignore_ascii_case(&entry.name))
        {
            return Ok(Table::view(&table_ref.name, &[], &[]));
        }
        let create = parse_view(entry)?;
        // A view does not see outer query columns or outer CTEs.
        let saved_withs = std::mem::take(&mut self.withs);
        self.views.push(entry.name.clone());
        let mut empty_frames = Vec::new();
        let names = self.view_select_columns(&create.select, &mut empty_frames);
        self.views.pop();
        self.withs = saved_withs;
        let names = if create.columns.is_empty() {
            names
        } else {
            create.columns
        };
        let affinities = vec![None; names.len()];
        Ok(Table::view(&table_ref.name, &names, &affinities))
    }

    fn view_select_columns(
        &mut self,
        select: &Select,
        frames: &mut Vec<Vec<Table>>,
    ) -> Vec<String> {
        let mut out = Vec::new();
        let _ = self.with_scope(&select.with, |this| {
            let local_tables = this.open_from(select, frames)?;
            out = select_column_names(select, &local_tables);
            Ok(())
        });
        out
    }

    fn with_scope<T>(
        &mut self,
        with: &Option<Rc<With>>,
        body: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let Some(with) = with else {
            return body(self);
        };
        self.withs.push(Rc::clone(with));
        let out = body(self);
        self.withs.pop();
        out
    }

    fn resolve_name(
        &mut self,
        qualifier: &Option<String>,
        name: &str,
        select: &Select,
        frames: &[Vec<Table>],
        aliases: bool,
    ) {
        if let Some(local) = frames.last() {
            if matches!(has_column(qualifier, name, local), Ok(true)) {
                return;
            }
            if aliases && qualifier.is_none() && alias_expr(name, select).is_some() {
                return;
            }
            for inner in frames[..frames.len() - 1].iter().rev() {
                match resolve(qualifier, name, inner) {
                    Ok(_) => return,
                    Err(err) if !err.to_string().starts_with("no such column: ") => return,
                    Err(_) => {}
                }
            }
        }
        match resolve(qualifier, name, self.outer_tables) {
            Ok(Bound::Column(col)) => {
                self.reads.insert(OuterRead::Column(col));
            }
            Ok(Bound::Rowid(src)) => {
                self.reads.insert(OuterRead::Rowid(src));
            }
            _ => {}
        }
    }

    fn resolve_bool(&mut self, value: bool, select: &Select, frames: &[Vec<Table>], aliases: bool) {
        if let Some(local) = frames.last() {
            if matches!(resolve_bool_column(value, local), Ok(Some(_)))
                || (aliases && alias_expr(bool_name(value), select).is_some())
                || frames[..frames.len() - 1]
                    .iter()
                    .rev()
                    .any(|inner| matches!(resolve_bool_column(value, inner), Ok(Some(_))))
            {
                return;
            }
        }
        if let Ok(Some(Bound::Column(col))) = resolve_bool_column(value, self.outer_tables) {
            self.reads.insert(OuterRead::Column(col));
        }
    }

    /// Walk `expr` with no `_` arm so any new `Expr` variant must be handled.
    fn visit_expr(
        &mut self,
        expr: &Expr,
        select: &Select,
        frames: &mut Vec<Vec<Table>>,
        aliases: bool,
    ) {
        match expr {
            Expr::Literal(_) | Expr::Outer { .. } => {}
            Expr::Column { table, name } => {
                self.resolve_name(table, name, select, frames, aliases);
            }
            Expr::Bool(value) => self.resolve_bool(*value, select, frames, aliases),
            Expr::IsTruth { value, truth, .. } => {
                self.visit_expr(value, select, frames, aliases);
                self.resolve_bool(*truth, select, frames, false);
            }
            Expr::Subquery(inner) | Expr::Exists(inner) => {
                let _ = self.visit_select(inner, frames);
            }
            Expr::InSelect {
                value,
                select: inner,
                ..
            } => {
                self.visit_expr(value, select, frames, aliases);
                let _ = self.visit_select(inner, frames);
            }
            Expr::Inner {
                test,
                select: inner,
                ..
            } => {
                if let SubqueryTest::In { value, .. } = test {
                    self.visit_expr(value, select, frames, aliases);
                }
                let _ = self.visit_select(inner, frames);
            }
            Expr::Not(inner)
            | Expr::Negate(inner)
            | Expr::BitNot(inner)
            | Expr::Plus(inner)
            | Expr::Cast { value: inner, .. } => {
                self.visit_expr(inner, select, frames, aliases);
            }
            Expr::Compare(_, left, right)
            | Expr::And(left, right)
            | Expr::Or(left, right)
            | Expr::Binary(_, left, right) => {
                self.visit_expr(left, select, frames, aliases);
                self.visit_expr(right, select, frames, aliases);
            }
            Expr::Pattern {
                value,
                pattern,
                escape,
                ..
            } => {
                self.visit_expr(value, select, frames, aliases);
                self.visit_expr(pattern, select, frames, aliases);
                if let Some(escape) = escape {
                    self.visit_expr(escape, select, frames, aliases);
                }
            }
            Expr::Aggregate { arg, separator, .. } => {
                if let Some(arg) = arg {
                    self.visit_expr(arg, select, frames, aliases);
                }
                if let Some(sep) = separator {
                    self.visit_expr(sep, select, frames, aliases);
                }
            }
            Expr::Between {
                value, low, high, ..
            } => {
                self.visit_expr(value, select, frames, aliases);
                self.visit_expr(low, select, frames, aliases);
                self.visit_expr(high, select, frames, aliases);
            }
            Expr::InList { value, list, .. } => {
                self.visit_expr(value, select, frames, aliases);
                for item in list {
                    self.visit_expr(item, select, frames, aliases);
                }
            }
            Expr::Case {
                base,
                branches,
                otherwise,
            } => {
                if let Some(base) = base {
                    self.visit_expr(base, select, frames, aliases);
                }
                for (when, then) in branches {
                    self.visit_expr(when, select, frames, aliases);
                    self.visit_expr(then, select, frames, aliases);
                }
                if let Some(otherwise) = otherwise {
                    self.visit_expr(otherwise, select, frames, aliases);
                }
            }
            Expr::Function { args, .. } => {
                for arg in args {
                    self.visit_expr(arg, select, frames, aliases);
                }
            }
            Expr::Raise { message, .. } => {
                if let Some(message) = message {
                    self.visit_expr(message, select, frames, aliases);
                }
            }
        }
    }
}

/// Column names exposed by `select` when its `FROM` tables are `tables`.
fn select_column_names(select: &Select, tables: &[Table]) -> Vec<String> {
    let mut names = Vec::new();
    for column in &select.columns {
        match column {
            ResultColumn::Star => {
                for table in tables {
                    names.extend(table.columns.iter().map(|c| c.name.clone()));
                }
            }
            ResultColumn::Expr { alias, expr, text } => {
                if let Some(alias) = alias {
                    names.push(alias.clone());
                } else {
                    let resolved = match expr {
                        Expr::Column { table, name } => resolve(table, name, tables)
                            .ok()
                            .and_then(|bound| super::expr::column_name(&bound, tables))
                            .unwrap_or_else(|| name.clone()),
                        Expr::Bool(value) => resolve_bool_column(*value, tables)
                            .ok()
                            .flatten()
                            .and_then(|bound| super::expr::column_name(&bound, tables))
                            .unwrap_or_else(|| text.clone()),
                        _ => text.clone(),
                    };
                    names.push(resolved);
                }
            }
        }
    }
    names
}

#[cfg(test)]
mod probe_capture {
    use super::*;
    use crate::exec::expr::Outer;
    use std::cell::RefCell;

    thread_local! {
        static ENABLED: RefCell<bool> = const { RefCell::new(false) };
        static STACK: RefCell<Vec<(usize, BTreeSet<OuterRead>)>> = const { RefCell::new(Vec::new()) };
    }

    fn outer_depth(mut outer: Option<&Outer>) -> usize {
        let mut depth = 0;
        while let Some(frame) = outer {
            depth += 1;
            outer = frame.parent;
        }
        depth
    }

    pub(crate) fn set_enabled(on: bool) {
        ENABLED.with(|e| *e.borrow_mut() = on);
    }

    pub(crate) fn begin_probe(frame: &Outer) -> Option<usize> {
        if !ENABLED.with(|e| *e.borrow()) {
            return None;
        }
        let depth = outer_depth(Some(frame));
        STACK.with(|s| s.borrow_mut().push((depth, BTreeSet::new())));
        Some(depth)
    }

    pub(crate) fn end_probe(token: Option<usize>) -> Option<BTreeSet<OuterRead>> {
        let depth = token?;
        STACK.with(|s| {
            let popped = s.borrow_mut().pop();
            debug_assert_eq!(popped.as_ref().map(|(d, _)| *d), Some(depth));
            popped.map(|(_, reads)| reads)
        })
    }

    pub(crate) fn record_actual(frame: &Outer, bound: &Bound) {
        let depth = outer_depth(Some(frame));
        let read = if let Bound::Column(col) = bound {
            OuterRead::Column(*col)
        } else if let Bound::Rowid(src) = bound {
            OuterRead::Rowid(*src)
        } else {
            return;
        };
        STACK.with(|s| {
            if let Some((_, reads)) = s.borrow_mut().iter_mut().rev().find(|(d, _)| *d == depth) {
                reads.insert(read);
            }
        });
    }
}

#[cfg(test)]
pub(crate) use probe_capture::{begin_probe, end_probe, record_actual};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::read_schema;
    use crate::sql::{parse, Statement};
    use crate::storage::Pager;
    use crate::{Database, MemStorage};

    fn db_with(setup: &str) -> Database {
        let mut db = Database::from_storage(Box::new(MemStorage::new(Vec::new()))).unwrap();
        db.query(setup).unwrap();
        db
    }

    fn probe_reads(setup: &str, outer_sql: &str) -> BTreeSet<OuterRead> {
        // Parse outer_sql and grab its first subquery inside result column 0 or WHERE.
        let path = std::env::temp_dir().join(format!(
            "rsqlite-outer-test-{}-{}.db",
            std::process::id(),
            setup.len() ^ outer_sql.len()
        ));
        let _ = std::fs::remove_file(&path);
        {
            let mut db = Database::open(&path).unwrap();
            db.query(setup).unwrap();
        }
        let select = parse(outer_sql)
            .unwrap()
            .into_iter()
            .find_map(|stmt| match stmt {
                Statement::Select(s) => Some(s),
                _ => None,
            })
            .unwrap();
        let mut pager = Pager::open(&path).unwrap();
        pager.begin().unwrap();
        let schema = read_schema(&mut pager).unwrap();
        drop(pager);
        let _ = std::fs::remove_file(&path);
        let tables: Vec<Table> = select
            .from
            .as_ref()
            .map(|from| {
                std::iter::once(&from.first)
                    .chain(from.joins.iter().map(|j| &j.table))
                    .map(|tr| {
                        let mut t = Table::find(&schema, &tr.name).unwrap();
                        if let Some(a) = &tr.alias {
                            t.name = a.clone();
                        }
                        t
                    })
                    .collect()
            })
            .unwrap_or_default();
        let sub = select
            .columns
            .iter()
            .find_map(|col| match col {
                ResultColumn::Expr {
                    expr: Expr::Subquery(s) | Expr::Exists(s),
                    ..
                } => Some(s.as_ref()),
                _ => None,
            })
            .unwrap();
        let withs: Vec<Rc<With>> = select.with.into_iter().collect();
        outer_reads(&schema, sub, &tables, &withs).unwrap()
    }

    #[test]
    fn finds_outer_reads_for_each_supported_form() {
        let setup = "CREATE TABLE t(a INTEGER, b INTEGER, true INTEGER);
            CREATE TABLE u(x INTEGER, y INTEGER);
            CREATE TABLE w(z INTEGER);
            CREATE VIEW v AS SELECT a AS x FROM t;
            CREATE VIEW v2(k) AS SELECT x FROM u;
            CREATE VIEW v_no_a AS SELECT y FROM u;";

        assert_eq!(
            probe_reads(
                setup,
                "SELECT (SELECT * FROM (SELECT 1 + 1 FROM u) s WHERE NOT (a = 1 OR +b = 2)) FROM t AS t_alias"
            ),
            BTreeSet::from([OuterRead::Column(0), OuterRead::Column(1)])
        );
        // Plain column and qualified column.
        assert_eq!(
            probe_reads(setup, "SELECT (SELECT x FROM u WHERE x = a) FROM t"),
            BTreeSet::from([OuterRead::Column(0)])
        );
        assert_eq!(
            probe_reads(setup, "SELECT (SELECT x FROM u WHERE x = t.b) FROM t"),
            BTreeSet::from([OuterRead::Column(1)])
        );
        // Subquery inside subquery (2 and 3 levels deep).
        assert_eq!(
            probe_reads(
                setup,
                "SELECT (SELECT x FROM u WHERE EXISTS (SELECT 1 FROM w WHERE z = t.a)) FROM t"
            ),
            BTreeSet::from([OuterRead::Column(0)])
        );
        assert_eq!(
            probe_reads(
                setup,
                "SELECT (SELECT x FROM u WHERE EXISTS (SELECT 1 FROM w WHERE z = u.y)) FROM t"
            ),
            BTreeSet::new()
        );
        // WITH CTE: column list, compound, recursive, CTE reading outer column.
        assert_eq!(
            probe_reads(
                setup,
                "SELECT (WITH c(k) AS (SELECT a) SELECT k FROM c) FROM t"
            ),
            BTreeSet::from([OuterRead::Column(0)])
        );
        assert_eq!(
            probe_reads(
                setup,
                "SELECT (WITH c AS (SELECT 1 AS a) SELECT a FROM c) FROM t"
            ),
            BTreeSet::new()
        );
        assert_eq!(
            probe_reads(
                setup,
                "SELECT (WITH c AS (SELECT 1 AS n UNION ALL SELECT t.b FROM u WHERE 0) SELECT n FROM c) FROM t"
            ),
            BTreeSet::from([OuterRead::Column(1)])
        );
        assert_eq!(
            probe_reads(
                setup,
                "SELECT (WITH c AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM c WHERE n < a) SELECT n FROM c) FROM t"
            ),
            BTreeSet::from([OuterRead::Column(0)])
        );
        // Outer WITH visible inside subquery.
        assert_eq!(
            probe_reads(
                setup,
                "WITH outer_c AS (SELECT 1 AS k) SELECT (SELECT k FROM outer_c WHERE k = a) FROM t"
            ),
            BTreeSet::from([OuterRead::Column(0)])
        );
        // Subquery in FROM (alias, STAR, correlated).
        assert_eq!(
            probe_reads(
                setup,
                "SELECT (SELECT s.a FROM (SELECT 1 AS a) AS s) FROM t"
            ),
            BTreeSet::new()
        );
        assert_eq!(
            probe_reads(
                setup,
                "SELECT (SELECT s.k FROM (SELECT t.a AS k FROM u) AS s) FROM t"
            ),
            BTreeSet::from([OuterRead::Column(0)])
        );
        assert_eq!(
            probe_reads(
                setup,
                "SELECT (SELECT x FROM (SELECT * FROM u) AS s WHERE x = b) FROM t"
            ),
            BTreeSet::from([OuterRead::Column(1)])
        );
        // View: shadows local column, falls through when missing, ignores outer WITH.
        assert_eq!(
            probe_reads(setup, "SELECT (SELECT x FROM v WHERE x = a) FROM t"),
            BTreeSet::from([OuterRead::Column(0)])
        );
        assert_eq!(
            probe_reads(setup, "SELECT (SELECT k FROM v2 WHERE k = 1) FROM t"),
            BTreeSet::new()
        );
        assert_eq!(
            probe_reads(setup, "SELECT (SELECT y FROM v_no_a WHERE y = a) FROM t"),
            BTreeSet::from([OuterRead::Column(0)])
        );
        // Result column alias shadows outer in WHERE/ORDER BY/GROUP BY/HAVING, not in result list.
        assert_eq!(
            probe_reads(setup, "SELECT (SELECT 1 AS a FROM u WHERE a = 1) FROM t"),
            BTreeSet::new()
        );
        assert_eq!(
            probe_reads(setup, "SELECT (SELECT a, 1 AS a FROM u) FROM t"),
            BTreeSet::from([OuterRead::Column(0)])
        );
        // rowid: shadowed by inner real table, not shadowed by view/CTE/FROM subquery.
        assert_eq!(
            probe_reads(setup, "SELECT (SELECT rowid FROM u) FROM t"),
            BTreeSet::new()
        );
        assert_eq!(
            probe_reads(setup, "SELECT (SELECT rowid) FROM t"),
            BTreeSet::from([OuterRead::Rowid(0)])
        );
        assert_eq!(
            probe_reads(setup, "SELECT (SELECT rowid FROM v) FROM t"),
            BTreeSet::from([OuterRead::Rowid(0)])
        );
        assert_eq!(
            probe_reads(setup, "SELECT (SELECT t.rowid FROM u) FROM t"),
            BTreeSet::from([OuterRead::Rowid(0)])
        );
        // TRUE / FALSE and IS TRUE.
        assert_eq!(
            probe_reads(setup, "SELECT (SELECT true FROM u) FROM t"),
            BTreeSet::from([OuterRead::Column(2)])
        );
        assert_eq!(
            probe_reads(setup, "SELECT (SELECT 1 IS TRUE FROM u) FROM t"),
            BTreeSet::from([OuterRead::Column(2)])
        );
        assert_eq!(
            probe_reads(
                setup,
                "SELECT (SELECT 1 AS \"true\" FROM u WHERE true = 1) FROM t"
            ),
            BTreeSet::new()
        );
        assert_eq!(
            probe_reads(setup, "SELECT (SELECT true FROM t AS t2) FROM t"),
            BTreeSet::new()
        );
        // Expressions covering every Expr arm, JOIN ON, compound ORDER BY,
        // nested scalar subquery, group_concat separator, and intermediate shadowing.
        assert_eq!(
            probe_reads(
                setup,
                "SELECT (SELECT CASE a WHEN 1 THEN -b ELSE ~0 END FROM u \
                 JOIN w ON w.z = a \
                 WHERE a BETWEEN 1 AND 2 AND a IN (1, 2) \
                 AND a IN (SELECT x FROM u WHERE x = b) \
                 AND (SELECT 1 FROM w WHERE z = a) = 1 \
                 AND CAST(a AS INT) LIKE '1%' ESCAPE b \
                 AND coalesce(a, 0) > 0 \
                 GROUP BY a HAVING group_concat(a, b) > 0 ORDER BY a LIMIT 1) FROM t"
            ),
            BTreeSet::from([OuterRead::Column(0), OuterRead::Column(1)])
        );
        // Compound ORDER BY inside a subquery.
        assert_eq!(
            probe_reads(
                setup,
                "SELECT (SELECT x FROM u UNION SELECT a FROM u ORDER BY b) FROM t"
            ),
            BTreeSet::from([OuterRead::Column(0), OuterRead::Column(1)])
        );
        // Intermediate frame shadows outer column and bool column.
        assert_eq!(
            probe_reads(
                setup,
                "SELECT (SELECT (SELECT a FROM w WHERE true = 1) FROM t AS t2) FROM t"
            ),
            BTreeSet::new()
        );
        // View, CTE with explicit columns, recursive CTE with star, circular view,
        // and bool column name inside derived table.
        let extra = "CREATE TABLE t(a INTEGER, b INTEGER, true INTEGER);
            CREATE TABLE u(x INTEGER, y INTEGER);
            CREATE VIEW cyc AS SELECT * FROM cyc;";
        assert_eq!(
            probe_reads(
                extra,
                "SELECT (WITH c AS (SELECT 1 + 1 UNION ALL SELECT 2 FROM c WHERE 0) SELECT * FROM c) FROM t"
            ),
            BTreeSet::new()
        );
        assert_eq!(
            probe_reads(extra, "SELECT (SELECT * FROM cyc) FROM t"),
            BTreeSet::new()
        );
        assert_eq!(
            probe_reads(
                extra,
                "SELECT (WITH c AS (SELECT x AS k, y FROM u UNION ALL SELECT x, y FROM c WHERE 0) SELECT k FROM c) FROM t"
            ),
            BTreeSet::new()
        );
        assert_eq!(
            probe_reads(
                extra,
                "SELECT (WITH c AS (SELECT * FROM u UNION ALL SELECT x, y FROM c WHERE 0) SELECT x FROM c) FROM t"
            ),
            BTreeSet::new()
        );
        assert_eq!(
            probe_reads(
                extra,
                "SELECT (SELECT s.true FROM (SELECT true FROM t AS t2) AS s) FROM t"
            ),
            BTreeSet::new()
        );
        // Expr::Inner (In and Scalar) and Expr::Raise with message via direct call.
        let inner_expr = Expr::Inner {
            test: SubqueryTest::In {
                negated: false,
                value: Box::new(Expr::Column {
                    table: None,
                    name: "a".into(),
                }),
                list: None,
            },
            affinity: None,
            select: Box::default(),
        };
        let raise_expr = Expr::Raise {
            action: crate::sql::ConflictAction::Abort,
            message: Some(Box::new(Expr::Column {
                table: None,
                name: "b".into(),
            })),
        };
        let outer_tables = [Table::view("t", &["a".into(), "b".into()], &[None, None])];
        let mut finder = Finder {
            schema: &[],
            withs: Vec::new(),
            running_ctes: Vec::new(),
            views: Vec::new(),
            outer_tables: &outer_tables,
            reads: BTreeSet::new(),
        };
        let dummy = Select::default();
        let mut frames = Vec::new();
        finder.visit_expr(&inner_expr, &dummy, &mut frames, false);
        finder.visit_expr(&raise_expr, &dummy, &mut frames, false);
        assert_eq!(
            finder.reads,
            BTreeSet::from([OuterRead::Column(0), OuterRead::Column(1)])
        );
        // Unresolvable column in outer_tables is ignored.
        let unknown = Expr::Column {
            table: None,
            name: "nope".into(),
        };
        finder.reads.clear();
        finder.visit_expr(&unknown, &dummy, &mut frames, false);
        assert!(finder.reads.is_empty());
        // Alias inside intermediate frame shadows outer bool.
        let bool_alias_select = Select {
            columns: vec![ResultColumn::Expr {
                expr: Expr::Literal(crate::value::Value::Integer(1)),
                alias: Some("true".into()),
                text: "1".into(),
            }],
            ..Select::default()
        };
        let bool_tables = [Table::view("u", &["x".into()], &[None])];
        let frames_with_local = vec![bool_tables.to_vec()];
        finder.resolve_bool(true, &bool_alias_select, &frames_with_local, true);
        assert!(finder.reads.is_empty());
        // Direct check of record_actual ignoring non-column/rowid bounds.
        let dummy_used = std::cell::Cell::new(false);
        let dummy_frame = crate::exec::expr::Outer {
            tables: &[],
            rowids: &[],
            values: &[],
            used: &dummy_used,
            parent: None,
        };
        record_actual(&dummy_frame, &Bound::Literal(crate::value::Value::Null));
        // Qualified table bypasses CTE lookup.
        assert_eq!(
            probe_reads(setup, "SELECT (SELECT x FROM main.u WHERE x = a) FROM t"),
            BTreeSet::from([OuterRead::Column(0)])
        );
        // Exercise empty-frame path in resolve_bool and non-SELECT/non-subquery skip in probe_reads.
        finder.reads.clear();
        finder.resolve_bool(true, &dummy, &[], false);
        assert!(finder.reads.is_empty());
        assert_eq!(
            probe_reads(
                setup,
                "CREATE TABLE _tmp_skip(z); SELECT 1, (SELECT x FROM u WHERE x = a) FROM t"
            ),
            BTreeSet::from([OuterRead::Column(0)])
        );
    }

    #[test]
    fn outer_reads_matches_actual_run_for_every_subquery_in_subquery_tests() {
        let cases: &[(&str, &[&str])] = &[
            (
                "CREATE TABLE t(a); INSERT INTO t VALUES (1), (2), (3);",
                &[
                    "SELECT (SELECT max(a) FROM t), EXISTS (SELECT 1 FROM t WHERE a > 100) FROM t LIMIT 1",
                    "SELECT a FROM t ORDER BY (SELECT 2), a",
                    "SELECT a FROM t WHERE a = (SELECT max(a) FROM t)",
                    "SELECT (SELECT rowid) FROM t",
                ],
            ),
            (
                "CREATE TABLE t(a); CREATE TABLE u(b); INSERT INTO t VALUES (1), (2); INSERT INTO u VALUES (2);",
                &["SELECT (SELECT b FROM u WHERE b = a) FROM t"],
            ),
            (
                "CREATE TABLE t(a); INSERT INTO t VALUES (1), (2), (NULL); CREATE TABLE e(n);",
                &[
                    "SELECT 2 IN (SELECT a FROM t), 2 NOT IN (SELECT a FROM t)",
                    "SELECT 5 IN (SELECT a FROM t), 5 NOT IN (SELECT a FROM t)",
                    "SELECT NULL IN (SELECT n FROM e), NULL NOT IN (SELECT n FROM e)",
                    "SELECT a FROM t WHERE a IN (SELECT a FROM t ORDER BY a DESC LIMIT 1)",
                    "SELECT a IN (SELECT n FROM e WHERE n = a), a IN (SELECT a) FROM t",
                ],
            ),
            (
                "CREATE TABLE t(a, b); INSERT INTO t VALUES (1, 'x'), (2, 'y'), (3, 'z'); CREATE TABLE e(n);",
                &[
                    "SELECT a FROM (SELECT a FROM t) s ORDER BY a",
                    "SELECT s.c FROM (SELECT a AS c FROM t ORDER BY a DESC LIMIT 2) AS s ORDER BY c",
                    "SELECT x.a FROM t JOIN (SELECT max(a) AS a FROM t) x ON t.a = x.a",
                    "SELECT count(*) FROM (SELECT a FROM (SELECT a FROM t WHERE a > 1))",
                    "SELECT n FROM (SELECT n FROM e)",
                    "SELECT * FROM (SELECT a, b FROM t WHERE a = 1)",
                ],
            ),
            (
                "CREATE TABLE e(v); INSERT INTO e VALUES (1), (2);",
                &[
                    "SELECT EXISTS (SELECT DISTINCT abs(-9223372036854775808) FROM e)",
                    "SELECT EXISTS (SELECT count(*) + abs(-9223372036854775808) FROM e)",
                    "SELECT EXISTS (SELECT abs(-9223372036854775808) FROM e GROUP BY v HAVING 1)",
                    "SELECT EXISTS (SELECT *, abs(-9223372036854775808) FROM e GROUP BY 1)",
                    "SELECT EXISTS (SELECT count(*) FROM e WHERE 0)",
                    "SELECT EXISTS (SELECT v FROM e GROUP BY v HAVING v > 5)",
                ],
            ),
            (
                "CREATE TABLE tb(true INTEGER); INSERT INTO tb VALUES (10);",
                &[
                    "SELECT (SELECT true) FROM tb",
                    "SELECT (SELECT 10 IS TRUE) FROM tb",
                ],
            ),
        ];
        probe_capture::set_enabled(true);
        for (setup, queries) in cases {
            let mut db = db_with(setup);
            for sql in *queries {
                let _ = db.query(sql).unwrap();
            }
        }
        probe_capture::set_enabled(false);
    }
}
