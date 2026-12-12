//! Advice-only workload linter (T17 slice 1).
//!
//! Parses a caller-supplied sequence of SQL statements (never
//! prepares or executes them — nothing is cached, populated, or
//! mutated) and reports coarse grouping findings over the parsed
//! ASTs: statements that scan the same tables, and aggregation
//! statements that group by the same keys. Automatic execution
//! fusion is explicitly **not** implemented here; findings are
//! advice for a human or a future opt-in planner pass. Fusion
//! across transaction/snapshot boundaries is unsafe on the current
//! engine (no cross-mode data version exists), which is why this
//! slice is diagnostics-only — see
//! `fork-work/reports/T17-query-fusion.md`.

use crate::alloc::Vec;
use crate::ast;
use crate::dialect::Dialect;
use crate::translate::expr::WalkControl;
use crate::util::{visit_stmt, walk_stmt_expressions, AstVisitor};
use crate::Result;

/// One linter finding: a set of statement indexes (into the input
/// slice) that look fusible / batchable together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkloadFinding {
    pub kind: WorkloadFindingKind,
    /// Sorted table names the grouped statements read.
    pub tables: Vec<String>,
    /// Debug rendering of the shared GROUP BY expressions, if any.
    pub group_by: Option<String>,
    /// Input statement indexes in this group, ascending.
    pub statements: Vec<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkloadFindingKind {
    /// ≥2 plain SELECTs over the same table set: one pass could
    /// serve all of them.
    RepeatedScanCandidate,
    /// ≥2 SELECTs grouping by the same keys over the same tables:
    /// one simultaneous aggregation could serve all of them.
    SimultaneousAggregationCandidate,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkloadReport {
    pub findings: Vec<WorkloadFinding>,
    /// Statements skipped because they are not SELECTs.
    pub skipped_non_select: Vec<usize>,
    /// SELECTs skipped because they contain nondeterministic scalar
    /// functions (never safe to fuse/reuse).
    pub skipped_volatile: Vec<usize>,
    /// Statements that failed to parse (indexes into the input).
    pub parse_errors: Vec<usize>,
}

struct TableCollector {
    tables: Vec<String>,
}

impl AstVisitor for TableCollector {
    fn expr(&mut self, _expr: &ast::Expr) -> Result<WalkControl> {
        Ok(WalkControl::Continue)
    }

    fn table(&mut self, name: &ast::QualifiedName) -> Result<()> {
        self.tables.push(name.name.as_str().to_string());
        Ok(())
    }
}

fn is_volatile_call(expr: &ast::Expr) -> bool {
    let ast::Expr::FunctionCall { name, .. } = expr else {
        return false;
    };
    let n = name.as_str();
    const VOLATILE: &[&str] = &[
        "random",
        "randomblob",
        "changes",
        "total_changes",
        "last_insert_rowid",
        "date",
        "time",
        "datetime",
        "julianday",
        "unixepoch",
        "strftime",
        "timediff",
        "sqlite_version",
        "turso_version",
        "sqlite_source_id",
        "load_extension",
        "attach",
        "detach",
        "nextval",
        "currval",
        "setval",
    ];
    VOLATILE.iter().any(|v| n.eq_ignore_ascii_case(v))
}

/// Analyze a workload of SQL statements without executing any of them.
///
/// Grouping is deliberately coarse and conservative: statements are
/// grouped by (sorted read-table set, GROUP BY expression rendering).
/// Anything not understood (parse errors, DML, volatile functions,
/// compound selects, VALUES branches, table-less selects) is
/// skipped, never guessed. Table collection recurses into
/// subqueries/CTEs, so groups are a conservative superset.
pub fn lint_workload(dialect: &dyn Dialect, statements: &[&str]) -> WorkloadReport {
    let mut report = WorkloadReport::default();
    // (tables, group_by) -> statement indexes, insertion ordered.
    let mut groups: Vec<(Vec<String>, Option<String>, Vec<usize>)> = Vec::new();

    for (idx, sql) in statements.iter().enumerate() {
        let (cmd, consumed) = match dialect.parse(sql) {
            Ok(parsed) => parsed,
            Err(_) => {
                report.parse_errors.push(idx);
                continue;
            }
        };
        let Some(cmd) = cmd else {
            report.parse_errors.push(idx);
            continue;
        };
        // Multi-statement input: the linter analyzes one statement per
        // input entry. A non-trivial unconsumed tail is reported as a
        // parse error rather than silently linting only the head.
        let tail = sql[consumed..].trim().trim_end_matches(';').trim();
        if !tail.is_empty() {
            report.parse_errors.push(idx);
            continue;
        }
        let ast::Cmd::Stmt(stmt) = &cmd else {
            report.skipped_non_select.push(idx);
            continue;
        };
        let select = match stmt {
            ast::Stmt::Select(select) => select,
            _ => {
                report.skipped_non_select.push(idx);
                continue;
            }
        };

        // Volatility: any nondeterministic scalar anywhere in the
        // statement disqualifies it from grouping. The AST here is
        // unbound (no Resolver available), so detection is by
        // function name against a conservative list mirroring
        // `Func::is_deterministic` false cases that vary across
        // statements. Unknown functions are treated conservatively
        // as volatile only when in this list; grouping is advice,
        // so a miss is a missed finding, never a wrong result.
        let mut volatile = false;
        let mut probe = |expr: &ast::Expr| -> Result<WalkControl> {
            if is_volatile_call(expr) {
                volatile = true;
            }
            Ok(WalkControl::Continue)
        };
        if walk_stmt_expressions(stmt, &mut probe).is_err() {
            report.parse_errors.push(idx);
            continue;
        }
        if volatile {
            report.skipped_volatile.push(idx);
            continue;
        }

        let mut collector = TableCollector { tables: Vec::new() };
        if visit_stmt(stmt, &mut collector).is_err() {
            report.parse_errors.push(idx);
            continue;
        }
        let mut tables = collector.tables;
        tables.sort();
        tables.dedup();

        // Compound selects and VALUES branches are not analyzed:
        // only the first branch's GROUP BY would key the group, which
        // would mis-describe the statement. Skipped silently by group
        // exclusion (advice-only tool; documented in module docs).
        let group_by = match &select.body.select {
            ast::OneSelect::Select { group_by, .. } => group_by.as_ref().map(|g| {
                g.exprs
                    .iter()
                    .map(|e| format!("{e:?}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            }),
            ast::OneSelect::Values(_) => continue,
        };
        if !select.body.compounds.is_empty() || tables.is_empty() {
            continue;
        }

        match groups
            .iter_mut()
            .find(|(t, g, _)| *t == tables && *g == group_by)
        {
            Some((_, _, members)) => members.push(idx),
            None => groups.push((tables, group_by, vec![idx])),
        }
    }

    for (tables, group_by, members) in groups {
        if members.len() < 2 {
            continue;
        }
        let kind = if group_by.is_some() {
            WorkloadFindingKind::SimultaneousAggregationCandidate
        } else {
            WorkloadFindingKind::RepeatedScanCandidate
        };
        report.findings.push(WorkloadFinding {
            kind,
            tables,
            group_by,
            statements: members,
        });
    }
    report
}

/// Render findings as plain-text advice lines (diagnostic API surface
/// for CLI/tests; no execution effect).
pub fn render_advice(report: &WorkloadReport) -> String {
    let mut out = String::new();
    for f in &report.findings {
        match f.kind {
            WorkloadFindingKind::SimultaneousAggregationCandidate => {
                out.push_str(&format!(
                    "statements {:?} aggregate the same tables {:?} by the same keys ({}): \
                     consider one simultaneous aggregation\n",
                    f.statements,
                    f.tables,
                    f.group_by.as_deref().unwrap_or("")
                ));
            }
            WorkloadFindingKind::RepeatedScanCandidate => {
                out.push_str(&format!(
                    "statements {:?} repeatedly scan tables {:?}: \
                     consider batching or a covering index\n",
                    f.statements, f.tables
                ));
            }
        }
    }
    out
}
