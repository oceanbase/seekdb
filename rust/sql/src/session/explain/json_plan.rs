// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! PostgreSQL JSON plans, derived from the same physical tree as execution.
use super::{select, system_view, Access, Oid, Parameters, QueryRows};
use crate::{
    rows::{BindingId, DeferredChecks},
    session::{functions, ReadPlan, Session},
    QuerySource,
};
use executor::plan::{
    Inner, PhysicalNode, PrimaryKeySelection, PrimaryScan, ScanAccess,
};
use executor::{ExecContext, PlanMetrics};
use serde_json::{json, Value};
use std::num::NonZeroUsize;
use values::ScalarValue;

type Node = PhysicalNode<BindingId, catalog::Oid>;

pub(in crate::session) struct Analysis<'a> {
    pub session: &'a Session,
    pub control: ExecContext<'a>,
    pub pending: &'a mut DeferredChecks,
    pub values: &'a [ScalarValue],
    pub buffers: bool,
    pub reads: u64,
}

impl Analysis<'_> {
    pub(super) fn run(
        &mut self,
        access: &Access<'_>,
        plan: &ReadPlan,
        metrics: &PlanMetrics,
        materialize: bool,
    ) -> error::Result<Vec<Vec<ScalarValue>>> {
        let checks = Default::default();
        let functions = functions::Calls::new(self.session, access).with_checks(&checks);
        let mut rows = Vec::new();
        let mut retained = 0;
        let control = self.control.with_metrics(metrics);
        let start = engine::thread_block_reads();
        functions.evaluate(|eval| {
            plan.execute(self.values, access, control, eval, |mut batches| {
                while let Some(batch) = batches.next_batch(NonZeroUsize::new(64).unwrap())? {
                    if materialize {
                        control.account_rows(&mut retained, &batch)?;
                        rows.extend(batch);
                    }
                }
                Ok(())
            })
        })?;
        self.reads += engine::thread_block_reads().wrapping_sub(start);
        self.pending.append(checks.into_inner());
        Ok(rows)
    }
}

pub(in crate::session) fn json_columns() -> Vec<crate::SelectColumn> {
    vec![system_view::column(b"QUERY PLAN", Oid::JSON)]
}

pub(in crate::session) fn json_plan(
    access: &Access<'_>,
    query: QuerySource<'_>,
    types: Parameters<'_>,
    verbose: bool,
    mut analysis: Option<&mut Analysis<'_>>,
) -> error::Result<QueryRows> {
    if query.node.as_query().is_none() {
        return super::mutation::insert_json(access, query, types);
    }
    let mut definitions = Vec::new();
    let mut main = if query.node.requires_cte_materialization() {
        if query.node.materialized_with_clause().is_recursive() {
            return Err(sql_error::unsupported());
        }
        let common = crate::session::write::cte::walk_definitions(
            access,
            query,
            types,
            analysis.as_ref().map(|a| a.control).unwrap_or_default(),
            &query.node.required_ctes(),
            |scope, part| {
                let (plan, rows) =
                    describe(scope, part, types, verbose, analysis.as_deref_mut(), true)?;
                let definition = query
                    .node
                    .materialized_with_clause()
                    .definitions()
                    .nth(scope.common.len())
                    .ok_or_else(sql_error::invalid_row)?;
                let name = std::str::from_utf8(definition.name.as_text())?;
                let mut plan = plan;
                plan["Parent Relationship"] = json!("InitPlan");
                plan["Subplan Name"] = json!(format!("CTE {name}"));
                definitions.push(plan);
                Ok(rows)
            },
        )?;
        let body = query.node.without_with_clause();
        describe(
            &access.with_common(&common),
            QuerySource {
                node: &body,
                ..query
            },
            types,
            verbose,
            analysis.as_deref_mut(),
            false,
        )?
        .0
    } else {
        describe(
            access,
            query,
            types,
            verbose,
            analysis.as_deref_mut(),
            false,
        )?
        .0
    };
    if !definitions.is_empty() {
        if let Some(children) = main["Plans"].as_array_mut() {
            definitions.append(children);
        }
        main["Plans"] = Value::Array(definitions);
    }
    if let Some(run) = analysis.filter(|run| run.buffers) {
        main["Shared Read Blocks"] = json!(run.reads);
    }
    rows(&json!([{"Plan": main}]).to_string())
}

pub(super) fn rows(text: &str) -> error::Result<QueryRows> {
    let result = values::ScalarValue::from_bytes(&Oid::JSON.sql_type(), text.as_bytes())
        .map_err(|_| sql_error::invalid_row())?;
    Ok((json_columns(), vec![vec![result]]))
}

fn describe(
    access: &Access<'_>,
    source: QuerySource<'_>,
    types: Parameters<'_>,
    verbose: bool,
    analysis: Option<&mut Analysis<'_>>,
    materialize: bool,
) -> error::Result<(Value, QueryRows)> {
    let ast = source.node.as_query().ok_or_else(sql_error::unsupported)?;
    let analyzed = select::analyze_select(
        access.resolver()?,
        b"",
        source,
        select::SelectPurpose::Execute(types),
        || Ok(access),
    )?;
    let input = if let [entry @ query::RangeTableEntry::Derived {
        query,
        column_aliases,
        ..
    }] = analyzed.query.relations.as_slice()
    {
        let prefix = std::str::from_utf8(entry.visible_name())?;
        let mut names = Vec::new();
        for (slot, column) in query.projection.iter().enumerate() {
            let name = column_aliases
                .get(slot)
                .map_or(column.display_name.as_ref(), |alias| alias.as_ref());
            names.push(format!("{prefix}.{}", std::str::from_utf8(name)?));
        }
        Some(names)
    } else {
        None
    };
    let mut origins = super::physical::Origins::default();
    let plan = select::plan_with_scans(
        access.resolver()?, analyzed,
        select::ScanParameters::Execute(analysis.as_ref().map_or(&[], |run| run.values)),
        Some(&mut |scan| origins.capture(scan)), |_| Ok(()),
    )?;
    let description = if materialize || !access.common.is_empty() {
        None
    } else {
        super::physical::Description::build(access, &plan, &origins, verbose)
    };
    let measured = match analysis {
        Some(run) => {
            let metrics = PlanMetrics::default();
            let rows = run.run(access, &plan, &metrics, materialize)?;
            Some((metrics, rows))
        }
        None => None,
    };
    if let Some(mut description) = description {
        let rows = if let Some((metrics, rows)) = measured {
            description.attach(&metrics);
            rows
        } else {
            Vec::new()
        };
        return Ok((description.json(), (plan.columns().to_vec(), rows)));
    }
    let (metrics, rows) = measured.unwrap_or_default();
    let mut root = render(access, &metrics, plan.root())?;
    let text = |test: parser::AstExpr<'_>| {
        let span = test.span();
        source
            .source
            .get(span.start..span.end)
            .filter(|s| !s.is_empty())
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
    };
    if let Some(predicate) = ast.filter().and_then(text) {
        annotate(
            plan.root(),
            &mut root,
            predicate,
            ast.having().and_then(text),
            input.filter(|_| verbose),
        );
    }
    if verbose {
        root["Output"] = json!(plan
            .columns()
            .iter()
            .map(|c| String::from_utf8_lossy(&c.name))
            .collect::<Vec<_>>());
    }
    combine_scan_filters(&mut root);
    Ok((root, (plan.columns().to_vec(), rows)))
}

// Follow one query block down to its predicate. On the way back, track
// projected slots, including hidden sort keys, until grouping changes the layout.
fn annotate(
    node: &Node,
    plan: &mut Value,
    predicate: &str,
    having: Option<&str>,
    input: Option<Vec<String>>,
) -> Option<Vec<String>> {
    use executor::plan::{Projection, ProjectionItem};
    let mut having = having;
    if let PhysicalNode::Filter { .. } = node {
        if let Some(test) = having.take() {
            plan["Filter"] = json!(test);
        } else {
            plan["Filter"] = json!(predicate);
            if let Some(columns) = &input {
                plan["Output"] = json!(columns);
            }
            return input;
        }
    }
    let child = node.unary_input()?;
    let mut columns = annotate(
        child,
        plan.get_mut("Plans")?.get_mut(0)?,
        predicate,
        having,
        input,
    )?;
    match node {
        PhysicalNode::Projection { expressions, .. } => match expressions {
            Projection::Prefix(len) => columns.truncate(*len),
            Projection::Expressions { items, .. } => {
                columns = items
                    .iter()
                    .map(|item| match item {
                        ProjectionItem::Forward(slot) => columns.get(slot.0).cloned(),
                        ProjectionItem::Constant(value) => Some(format!("{value:?}")),
                        ProjectionItem::Compute { expr, .. } => {
                            let mut refs = Vec::new();
                            expr.visit_inputs(&mut |slot| refs.push(columns.get(slot.0).cloned()));
                            let refs = refs.into_iter().collect::<Option<Vec<_>>>()?;
                            Some(format!("expression({})", refs.join(", ")))
                        }
                    })
                    .collect::<Option<Vec<_>>>()?;
            }
        },
        PhysicalNode::Sort { .. }
        | PhysicalNode::Distinct { .. }
        | PhysicalNode::Page { .. }
        | PhysicalNode::Limit { .. }
        | PhysicalNode::LockRows { .. } => {}
        _ => return None,
    }
    plan["Output"] = json!(columns);
    Some(columns)
}

// A join can have an implicit table or index-probe input in place of
// a separate Scan node. Preserve its access method and physical index.
enum ScanSource<'a> {
    Access(&'a ScanAccess<catalog::Oid>),
    Table,
    Probe(catalog::Oid),
}

fn scan(access: &Access<'_>, table: &BindingId, source: ScanSource<'_>) -> error::Result<Value> {
    if let Some(slot) = table.common_slot() {
        let name = &access
            .common
            .get(slot)
            .ok_or_else(sql_error::invalid_row)?
            .name;
        return Ok(json!({"Node Type": "CTE Scan", "CTE Name": std::str::from_utf8(name)?}));
    }
    if table.is_virtual() {
        return Ok(json!({"Node Type": "Function Scan"}));
    }
    let binding = access.binding(table)?;
    let mut leaves = binding.leaves();
    let relation = match (leaves.next(), leaves.next()) {
        (Some((_, leaf)), None) => leaf,
        _ => &binding.table,
    };
    let kind = match source {
        ScanSource::Table
        | ScanSource::Access(ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full))) => "Seq Scan",
        ScanSource::Access(ScanAccess::Table(PrimaryScan::ParallelRanges(_))) => "Parallel Seq Scan",
        ScanSource::Access(ScanAccess::BitmapOr(_) | ScanAccess::BitmapProbes { .. }) => "Bitmap Heap Scan",
        ScanSource::Access(ScanAccess::Secondary { key, .. }) => super::relational::index_kind(key),
        ScanSource::Probe(_) | ScanSource::Access(ScanAccess::Table(PrimaryScan::Serial(_))
            | ScanAccess::Ann(_) | ScanAccess::Fulltext(_)) => "Index Scan",
    };
    let mut plan = json!({"Node Type": kind, "Relation Name": relation.name.as_str()});
    let name_index = |plan: &mut Value, oid| -> error::Result<()> {
        if let Some(index) = relation.indexes().iter().find(|index| index.oid == oid) {
            plan["Index Name"] = json!(std::str::from_utf8(&index.name)?);
        }
        Ok(())
    };
    // One bitmap path can hold several equality keys. Only distinct
    // physical paths are separate bitmap scans, with no invented counters.
    let mut probes = Vec::new();
    let mut bitmap = |oid| -> error::Result<()> {
        let mut probe = json!({"Node Type": "Bitmap Index Scan"});
        name_index(&mut probe, oid)?;
        probes.push(probe);
        Ok(())
    };
    let mut intersection = false;
    match source {
        ScanSource::Access(ScanAccess::BitmapOr(paths)) => {
            for (index, _) in paths { bitmap(*index)?; }
        }
        ScanSource::Access(ScanAccess::BitmapProbes { paths, intersection: intersect }) => {
            intersection = *intersect;
            for (index, _) in paths { bitmap(*index)?; }
        }
        ScanSource::Access(ScanAccess::Secondary { index, .. }) if kind == "Bitmap Heap Scan" => bitmap(*index)?,
        ScanSource::Access(ScanAccess::Secondary { index, .. }) => name_index(&mut plan, *index)?,
        ScanSource::Probe(index) => name_index(&mut plan, index)?,
        _ => {}
    }
    if probes.len() > 1 {
        let method = if intersection { "BitmapAnd" } else { "BitmapOr" };
        plan["Plans"] = json!([{"Node Type": method, "Plans": probes}]);
    } else if !probes.is_empty() {
        plan["Plans"] = Value::Array(probes);
    }
    Ok(plan)
}

// PostgreSQL reports the rows that passed a scan filter as Actual Rows.
// Keep the executor's pre-filter count visible as Rows Removed by Filter.
fn combine_scan_filters(plan: &mut Value) {
    if let Some(children) = plan.get_mut("Plans").and_then(Value::as_array_mut) {
        for child in children {
            combine_scan_filters(child);
        }
    }
    if plan["Node Type"] != "Filter" || plan["Plans"][0]["Relation Name"].is_null() {
        return;
    }
    let mut scan = plan["Plans"][0].take();
    if let (Some(input), Some(output)) =
        (scan["Actual Rows"].as_f64(), plan["Actual Rows"].as_f64())
    {
        if scan["Actual Loops"] == plan["Actual Loops"] {
            scan["Rows Removed by Filter"] = json!(input - output);
        }
    }
    for key in ["Filter", "Output", "Actual Rows", "Actual Loops"] {
        if !plan[key].is_null() {
            scan[key] = plan[key].take();
        }
    }
    *plan = scan;
}

// Keep the physical tree in place until the executor's node counters have
// been read. WITH NO DATA has a real plan and no executed nodes.
pub(in crate::session) fn physical_lines(
    access: &Access<'_>, plan: &ReadPlan, metrics: Option<&PlanMetrics>,
) -> error::Result<Vec<String>> {
    fn describe_node(node: &Value, depth: usize, analyze: bool, lines: &mut Vec<String>) -> error::Result<()> {
        let mut line = if depth == 0 { String::new() } else {
            format!("{}->  ", " ".repeat(depth * 6 - 4))
        };
        let kind = node["Node Type"].as_str().ok_or_else(sql_error::invalid_row)?;
        line.push_str(kind);
        if let Some(index) = node["Index Name"].as_str() {
            let link = if kind == "Bitmap Index Scan" { "on" } else { "using" };
            line.push_str(&format!(" {link} {index}"));
        }
        if let Some(relation) = node["Relation Name"].as_str() {
            line.push_str(&format!(" on {relation}"));
        }
        // Bitmap operations and hash builds execute inside the owning
        // scan or join and do not have independent node counters.
        if analyze && !matches!(kind, "Bitmap Index Scan" | "BitmapOr" | "BitmapAnd" | "Hash") {
            match (node["Actual Rows"].as_f64(), node["Actual Loops"].as_u64()) {
                (Some(rows), Some(loops)) => line.push_str(&format!(" (actual rows={rows:.2} loops={loops})")),
                _ => line.push_str(" (never executed)"),
            }
        }
        lines.push(line);
        for child in node["Plans"].as_array().into_iter().flatten() {
            describe_node(child, depth + 1, analyze, lines)?;
        }
        Ok(())
    }

    let empty = PlanMetrics::default();
    let mut tree = render(access, metrics.unwrap_or(&empty), plan.root())?;
    // A constant projection and its single dummy input form one SQL Result.
    if matches!(plan.root(), PhysicalNode::Projection { input, .. } if matches!(**input, PhysicalNode::OneRow)) {
        tree.as_object_mut().ok_or_else(sql_error::invalid_row)?.remove("Plans");
    }
    combine_scan_filters(&mut tree);
    let mut lines = Vec::new();
    describe_node(&tree, 0, metrics.is_some(), &mut lines)?;
    Ok(lines)
}

fn render(access: &Access<'_>, metrics: &PlanMetrics, node: &Node) -> error::Result<Value> {
    use PhysicalNode::*;
    let measured = |mut plan: Value| {
        if let Some(stats) = metrics.get(node).filter(|s| s.loops > 0) {
            plan["Actual Loops"] = json!(stats.loops);
            plan["Actual Rows"] = json!(stats.rows as f64 / stats.loops as f64);
        }
        Ok(plan)
    };
    let mut children = Vec::new();
    if let Some(input) = node.unary_input() {
        children.push(render(access, metrics, input)?);
    }
    let kind = match node {
        OneRow | Images { .. } | Projection { .. } | BindOuter { .. } => "Result",
        Recursive { .. } => "Recursive Union",
        Sample { .. } => "Sample Scan",
        Values { .. } => "Values Scan",
        FunctionScan { .. } => "Function Scan",
        ScalarSubquery { .. } => "Subquery Scan",
        ProjectSet { .. } => "ProjectSet",
        Filter { .. } => "Filter",
        Sort { presorted, .. } => if *presorted > 0 { "Incremental Sort" } else { "Sort" },
        Gather { keys, .. } => if keys.is_empty() { "Gather" } else { "Gather Merge" },
        Distinct { .. } => "Unique",
        SetOp { .. } => "SetOp",
        Aggregate { .. } => "Aggregate",
        WindowAggregates { .. } | WindowRows { .. } => "WindowAgg",
        LockRows { .. } => "LockRows",
        Page { .. } | Limit { .. } => "Limit",
        MergeAppend { children: branches, .. } => {
            for branch in branches.iter() {
                children.push(render(access, metrics, branch)?);
            }
            "Merge Append"
        }
        Append { children: branches } | ValueRows { children: branches } => {
            for branch in branches {
                children.push(render(access, metrics, branch)?);
            }
            if matches!(node, ValueRows { .. }) { "Values Scan" } else { "Append" }
        }
        ScalarApply { outer, probes } => {
            children.push(render(access, metrics, outer)?);
            for probe in probes {
                children.push(render(access, metrics, &probe.input)?);
            }
            "Subquery Scan"
        }
        Scan { table, access: path } => return measured(scan(access, table, ScanSource::Access(path))?),
        SubqueryFilter { outer, inner, .. } | Join { outer, inner, .. } => {
            children.push(render(access, metrics, outer)?);
            children.push(match inner {
                Inner::Table(table) => scan(access, table, ScanSource::Table)?,
                Inner::Query(plan) => render(access, metrics, &plan.root)?,
            });
            use executor::plan::JoinMethod;
            match node {
                Join { method: JoinMethod::Hash { .. } | JoinMethod::RecordHash { .. }, .. } => "Hash Join",
                Join { method: JoinMethod::HashPairs { build_left, .. }, .. } => {
                    if *build_left { children.reverse(); }
                    let build = children.pop().ok_or_else(sql_error::invalid_row)?;
                    children.push(json!({"Node Type": "Hash", "Plans": [build]}));
                    "Hash Join"
                }
                Join { method: JoinMethod::CountedHash { .. }, .. } => "Hash Join",
                Join { method: JoinMethod::HashRightSemi { .. }, .. } => "Hash Join",
                Join { method: JoinMethod::MergeRightAnti { .. }, .. } => "Merge Join",
                Join { method: JoinMethod::ConstantFull { .. } | JoinMethod::Merge { .. } | JoinMethod::RecordMerge { .. } | JoinMethod::MergeUsing { .. } | JoinMethod::MergeFromRight { .. } | JoinMethod::MergeDescending { .. } | JoinMethod::OrderedFull { .. }, .. } => "Merge Join",
                _ => "Nested Loop",
            }
        }
        IndexNestedLoopJoin(join) => {
            children.push(render(access, metrics, &join.outer)?);
            children.push(scan(access, &join.inner.table, ScanSource::Probe(join.inner.index))?);
            "Nested Loop"
        }
    };
    let mut plan = json!({"Node Type": kind});
    if let Join { method: executor::plan::JoinMethod::HashPairs { build_left, .. }, condition, .. } = node {
        plan["Join Type"] = json!(super::hash_pair_type(condition.output, condition.left_nulls.is_some(), *build_left));
    }
    if let Aggregate { hashed: true, .. } = node {
        plan["Strategy"] = json!("Hashed");
    }
    if let SetOp { operator, hashed, .. } = node {
        plan["Strategy"] = json!(if *hashed { "Hashed" } else { "Sorted" });
        plan["Command"] = json!(operator.command());
    }
    if let Gather { splits, mode, .. } = node {
        use executor::plan::GatherMode;
        plan["Workers Planned"] = json!(match mode {
            GatherMode::Ranges => 1 + splits.len(),
            GatherMode::Partitions { workers, .. } => *workers,
            GatherMode::SingleCopy => 1,
        });
    }
    if !children.is_empty() {
        plan["Plans"] = Value::Array(children);
    }
    measured(plan)
}
