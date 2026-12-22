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

//! Text plans use the same prepared scan and partition selection as execution.
//! Only EXPLAIN retains SQL expressions for display.
mod json_plan;
mod physical;
mod measured;
pub(super) use measured::analyze_text;
mod relational;
mod records;
mod recursive;
pub(super) mod mutation;
pub(super) use json_plan::{Analysis, physical_lines, json_columns, json_plan};

use super::{Access, Oid, Parameters, QueryRows};
use crate::select::hash_pair_type;
use crate::{select, system_view};
use query::{Expr, Function, Predicate};

fn primary_scan_kind(scan: &executor::plan::PrimaryScan) -> &'static str {
    use executor::plan::{PrimaryKeySelection, PrimaryScan};
    match scan {
        PrimaryScan::Serial(PrimaryKeySelection::Full) => "Seq Scan",
        PrimaryScan::Serial(PrimaryKeySelection::Point(_)) | PrimaryScan::Point(_) => "Primary Key Lookup",
        PrimaryScan::Serial(PrimaryKeySelection::Range { .. }) => "Primary Key Range Scan",
        PrimaryScan::ParallelRanges(_) => "Parallel Seq Scan",
    }
}

fn index_name(table: &catalog::Relation, oid: Oid) -> Option<&[u8]> {
    if table.primary_index_oid() == Some(oid) {
        return table.primary_name.as_deref().map(str::as_bytes);
    }
    table.indexes().iter().find(|index| index.oid == oid).map(|index| index.name.as_slice())
}

struct Barrier {
    name: String,
    output: Vec<String>,
    terms: Vec<String>,
    // Each nonempty inline query block lowers to one Filter. A transparent
    // projection between two barriers need not have a filter of its own.
    groups: Vec<usize>,
}

fn barrier_filters<T, I>(mut node: &executor::plan::PhysicalNode<T, I>, barriers: &[Barrier]) -> bool {
    use executor::plan::PhysicalNode;
    for &count in barriers.iter().flat_map(|layer| &layer.groups) {
        while let PhysicalNode::Projection { input, .. } | PhysicalNode::Limit { input, .. }
            | PhysicalNode::Aggregate { input, .. } | PhysicalNode::Sort { input, .. } = node
        {
            node = input;
        }
        let PhysicalNode::Filter { input, predicates } = node else { return false };
        if predicates.len() != count { return false; }
        node = input;
    }
    true
}

fn wrap_scan(
    lines: Vec<String>, parent: Option<select::ScanParent>, keys: &[String], barriers: &[Barrier],
) -> Vec<String> {
    if parent.is_none() && barriers.is_empty() { return lines; }
    let mut tree = Vec::new();
    match parent {
        Some(select::ScanParent::Limit) => tree.push("Limit".into()),
        Some(select::ScanParent::Aggregate) => tree.push("Aggregate".into()),
        Some(select::ScanParent::Sort) => {
            tree.push("Sort".into());
            tree.push(format!("  Sort Key: {}", keys.join(", ")));
        }
        None => {}
    }
    let mut prefix = String::new();
    let mut indent = String::new();
    for layer in barriers {
        if !tree.is_empty() {
            prefix = format!("{indent}  ->  ");
            indent.push_str("      ");
        }
        tree.push(format!("{prefix}Subquery Scan on {}", layer.name));
        if !layer.output.is_empty() {
            tree.push(format!("{indent}  Output: {}", layer.output.join(", ")));
        }
        append_filter(&mut tree, &format!("{indent}  "), &layer.terms);
    }
    for (i, line) in lines.into_iter().enumerate() {
        let edge = if i == 0 { "  ->  " } else { "      " };
        tree.push(format!("{indent}{edge}{line}"));
    }
    tree
}

fn scan_alias(name: &str, alias: Option<&str>) -> String {
    alias.filter(|label| *label != name)
        .map(|label| format!(" {}", sql_types::postgres::identifier::quote(label.to_owned())))
        .unwrap_or_default()
}

pub(super) fn columns() -> Vec<crate::SelectColumn> {
    vec![system_view::column(b"QUERY PLAN", Oid::TEXT)]
}

pub(super) fn describe(
    access: &Access<'_>,
    query: crate::QuerySource<'_>,
    types: Parameters<'_>,
    verbose: bool,
) -> error::Result<QueryRows> {
    if query.node.as_query().is_none() { return mutation::describe(access, query, types, verbose); }
    if !verbose {
        if let Some(lines) = super::write::commands::membership::explain(access, query, types)? {
            return Ok((columns(), lines.into_iter().map(|s| vec![system_view::text(s)]).collect()));
        }
    }
    if query.node.with_clause().is_recursive() {
        if let Some(rows) = recursive::describe(access, query, types, verbose)? {
            return Ok(rows);
        }
    }
    if !query.node.with_clause().is_recursive() && query.node.with_clause().definitions().len() > 0 {
        if let Some(node) = query.node.inline_shared_literals() {
            return describe(access, crate::QuerySource { node: &node, ..query }, types, verbose);
        }
        if let Some(rows) = recursive::ordinary::describe(access, query, types, verbose)? {
            return Ok(rows);
        }
    }
    let resolver = access.resolver()?;
    let analyzed = select::analyze_select(
        resolver,
        b"",
        query,
        select::SelectPurpose::Execute(types),
        || Ok(access),
    )?;
    // Keep the original labels for direct scans. A folded stack of filters
    // and projections needs its base scope after view expansion instead.
    let range = analyzed.query.relations.first()
        .map(|source| String::from_utf8_lossy(source.visible_name())).unwrap_or_default();
    let mut terms = analyzed.query.filter.iter()
        .map(|p| filter(resolver, &analyzed.query, &range, p))
        .collect::<error::Result<Vec<_>>>();
    let mut filters = analyzed.query.filter.clone();
    let mut base_count = None;
    let mut pushed = 0;
    let had_subqueries = !analyzed.query.subqueries.is_empty();
    let sort_keys = measured::Ordered::sort_keys(resolver, &analyzed.query, false).unwrap_or_default();
    let joined = analyzed.query.relations.len() > 1;
    let mut alias = match analyzed.query.relations.as_slice() {
        [query::RangeTableEntry::Table(r)] => r
            .alias
            .as_ref()
            .map(|s| String::from_utf8_lossy(s).into_owned()),
        _ => None,
    };
    let mut output = None;
    let mut barriers = Vec::new();
    let mut exposed_terms = None;
    let ordered = (!verbose).then(|| measured::Ordered::capture(resolver, &analyzed.query)).flatten();
    let mut relational = None;
    let mut joins = None;
    let mut partition_pairs = None;
    let mut partition_groups = None;
    let mut loops = None;
    let mut partial = None;
    let mut page = None;
    let mut product = None;
    let mut pruned = None;
    let mut origins = physical::Origins::default();
    let mut plan = select::plan_with_scans(resolver, analyzed, crate::select::ScanParameters::Execute(&[]),
        Some(&mut |scan| origins.capture(scan)), |expanded| {
        if joined || had_subqueries && expanded.subqueries.is_empty() {
            if let [query::RangeTableEntry::Table(table)] = expanded.relations.as_slice() {
                alias = table.alias.as_ref().map(|s| String::from_utf8_lossy(s).into_owned());
                // A removed self join can replace a strict equality with a
                // null test, or move a join condition to the surviving scan.
                if filters != expanded.filter {
                    filters = expanded.filter.clone();
                    terms = filters.iter().map(|p| {
                        if matches!(p, Predicate::Truth(Expr::Call { function: Function::ArrayComparison { .. }, .. })) {
                            return render_filter(resolver, expanded, None, p, verbose);
                        }
                        Ok(resolver.plan_term(None, expanded, &Expr::Predicate(Box::new(p.clone())), verbose)?)
                    }).collect::<error::Result<Vec<_>>>();
                }
            }
        }
        if let Some(scan) = nested_scan(resolver, expanded, filters.len(), verbose)? {
            // A transparent view keeps exposed labels on a sequential scan.
            // Index keys always refer to the rewritten base attributes.
            let base_terms = scan.filters.iter().map(|p| {
                // A barrier keeps its child in a separate query scope. Render a
                // comparison as a unit so each operand retains its peer's type.
                if !scan.barriers.is_empty() && matches!(p, Predicate::Compare { .. }) {
                    let expr = Expr::Predicate(Box::new(p.clone()));
                    return Ok(resolver.plan_term(None, scan.base, &expr, verbose)?);
                }
                filter(resolver, scan.base, &scan.range, p)
            }).collect();
            let original = std::mem::replace(&mut terms, base_terms);
            if scan.barriers.is_empty() && scan.filters.len() == filters.len() {
                exposed_terms = Some(original);
            }
            barriers = scan.barriers;
            alias = scan.alias;
            base_count = Some(scan.base.filter.len());
            pushed = scan.pushed;
            filters = scan.filters;
            if verbose && !barriers.is_empty() {
                output = describe_output(resolver, scan.base, true, true)?;
            }
        }
        if verbose {
            page = relational::page::Labels::capture(resolver, expanded);
            product = recursive::ordinary::Product::capture(resolver, expanded);
        }
        if !verbose {
            if access.settings.is_some_and(|(_, s)| s.boolean(variables::Key::EnablePartitionwiseAggregate)) {
                partition_groups = relational::partition_groups::Labels::capture(resolver, expanded);
            }
            partial = relational::partial::Labels::capture(resolver, expanded);
            joins = relational::joins::Labels::capture(resolver, expanded);
            if query.settings.joins.partitionwise {
                partition_pairs = relational::joins::partition_pairs::Labels::capture(resolver, expanded);
            }
            loops = relational::joins::loops::Labels::capture(resolver, expanded);
        }
        pruned = relational::Pruned::capture(resolver, expanded);
        relational = relational::Terms::capture(resolver, expanded, verbose, joined);
        if verbose && relational.is_none() && barriers.is_empty() {
            output = describe_output(resolver, expanded, false, base_count.is_some())?;
        }
        Ok(())
    })?;
    if let Some(description) = physical::Description::build(access, &plan, &origins, verbose) {
        return Ok((columns(), description.text().into_iter().map(|s| vec![system_view::text(s)]).collect()));
    }
    // Render the worker's plan with the same relation labels and scan
    // details as a local query. Only a physical single-copy Gather wraps it.
    use executor::plan::PhysicalNode;
    let single = matches!(plan.root(), PhysicalNode::Gather { mode: executor::plan::GatherMode::SingleCopy, .. });
    if single {
        let root = plan.root_mut();
        if let PhysicalNode::Gather { input, .. } = root {
            *root = *std::mem::replace(input, Box::new(PhysicalNode::OneRow));
        }
    }
    let finish = |mut lines: Vec<String>| -> error::Result<QueryRows> {
        if single {
            let mut tree = vec!["Gather".to_owned(), "  Workers Planned: 1".into(), "  Single Copy: true".into()];
            for (i, line) in lines.into_iter().enumerate() {
                let prefix = if i == 0 { "  ->  " } else { "      " };
                tree.push(format!("{prefix}{line}"));
            }
            lines = tree;
        }
        Ok((columns(), lines.into_iter().map(|s| vec![system_view::text(s)]).collect()))
    };
    if let Some(lines) = relational::joins::singleton::comparison(plan.root(), verbose)
        .or_else(|| relational::joins::singleton::filtered_product(plan.root(),verbose))
        .or_else(|| (!verbose).then(|| relational::joins::singleton::full_pair(resolver, plan.root())).flatten())
        .or_else(|| (!verbose).then(|| relational::joins::singleton::lateral_append(plan.root())).flatten())
    {
        return finish(lines);
    }
    if let Some(lines) = partition_groups.and_then(|p| p.render(access, plan.root())) {
        return finish(lines);
    }
    if let Some(lines) = pruned.and_then(|p| p.render(access, &plan, verbose)) {
        return finish(lines);
    }
    if let Some(lines) = product.and_then(|p| p.render(access, plan.root(), verbose)) {
        return finish(lines);
    }
    if let Some(lines) = ordered.and_then(|labels| labels.render(access, plan.root(), None)) {
        return finish(lines);
    }
    let raw_plan = || {
        let bindings = access.bindings.borrow();
        let text = plan.explain_extended(
            |table| {
                bindings
                    .iter()
                    .find(|b| b.table.version() == table.version)
                    .map_or(b"<virtual>", |b| b.table.name.as_bytes())
            },
            |id| {
                bindings
                    .iter()
                    .find_map(|b| index_name(&b.table, *id))
                    .unwrap_or(b"<unknown>")
            },
        );
        text.lines().map(str::to_owned).collect::<Vec<_>>()
    };
    let finish_scan = |lines, parent| {
        if !barriers.is_empty() && !barrier_filters(plan.root(), &barriers) {
            return finish(raw_plan());
        }
        finish(wrap_scan(lines, parent, &sort_keys, &barriers))
    };
    let alias = output.as_ref().and_then(|o| o.alias.clone()).or(alias);
    // Scan keys and heap slots refer to the innermost block only.
    let base_count = base_count.unwrap_or(filters.len());
    let mut lines = Vec::new();
    let heap_scan = plan.tuple_scan().and_then(|(scan, index, key, _)| {
        match key.heap {
            Some(executor::plan::HeapFetch::Condition(slot) | executor::plan::HeapFetch::NamePrefix(slot)) => Some((scan, index, slot)),
            _ => None,
        }
    });
    let heap_scan = if let Some((scan, oid, value)) = plan.point_index().filter(|(s, _, _)| !s.is_virtual()) {
        let table = access.resolve(scan)?;
        let index = table.logical_indexes().find(|i| i.oid == *oid).ok_or_else(sql_error::invalid_row)?;
        codegen::point_condition(&filters[..base_count], index.column, value)
            .map(|slot| (scan, oid, slot))
    } else {
        heap_scan
    };
    let ordered_heap = plan.tuple_scan().filter(|(_, _, key, _)|
        matches!(key.heap, Some(executor::plan::HeapFetch::Ordered)));
    // Pruning can leave just one scan. Its filters and alias belong to the
    // surviving branch, not to the original outer SELECT.
    let set_plan = relational.as_ref().and_then(|terms| terms.render_set(access, plan.root()));
    if let Some(rendered) = partial.and_then(|labels| labels.render(access, plan.root()))
        .or(set_plan).or_else(|| page.and_then(|labels| labels.render(access, plan.root()))) {
        lines = rendered;
    } else if let Some((scan, oid, _, parent)) = ordered_heap {
        let root = access.resolve(scan)?;
        let name = index_name(&root, *oid).ok_or_else(sql_error::invalid_row)?;
        let name = sql_types::postgres::identifier::quote(std::str::from_utf8(name)?.to_owned());
        let relation = sql_types::postgres::identifier::quote(root.name.clone());
        let suffix = scan_alias(&root.name, alias.as_deref());
        lines.push(format!("Index Scan using {name} on {relation}{suffix}"));
        let terms = terms?;
        if !terms.is_empty() {
            let condition = if terms.len() == 1 { terms.join("") } else { format!("({})", terms.join(" AND ")) };
            lines.push(format!("  Filter: {condition}"));
        }
        return finish_scan(lines, parent);
    } else if let Some((scan, oid, slot)) = heap_scan.filter(|(_, _, slot)| *slot < base_count) {
        let table = access.resolve(scan)?;
        let index = table.indexes().iter().find(|i| i.oid == *oid);
        let name = index_name(&table, *oid).ok_or_else(sql_error::invalid_row)?;
        let name = sql_types::postgres::identifier::quote(std::str::from_utf8(name)?.to_owned());
        let relation = sql_types::postgres::identifier::quote(table.name.clone());
        let terms = terms?;
        let suffix = scan_alias(&table.name, alias.as_deref());
        let condition = if let Some(scan) = &output {
            lines.push(format!("Index Scan using {name} on {}.{relation}{suffix}", scan.schema));
            lines.push(format!("  Output: {}", scan.index_columns.as_ref().unwrap_or(&scan.columns).join(", ")));
            scan.conditions.get(slot).and_then(Option::as_ref).unwrap_or(&terms[slot])
        } else {
            lines.push(format!("Index Scan using {name} on {relation}{suffix}"));
            &terms[slot]
        };
        let prefix = plan.tuple_scan().and_then(|(_, _, key, _)|
            matches!(key.heap, Some(executor::plan::HeapFetch::NamePrefix(_))).then_some(&key.bound));
        if table.primary_index_oid() == Some(*oid) {
            let (_, _, key, parent) = plan.tuple_scan().ok_or_else(sql_error::invalid_row)?;
            if let Predicate::Compare {
                left: Expr::Call { function: Function::Record, operands: fields, .. },
                right: Expr::Call { function: Function::Record, operands: values, .. }, ..
            } = &filters[slot] {
                // An INCLUDE column cannot tighten the physical prefix.
                let row = |items: &[Expr]| -> error::Result<String> {
                    let items = items.get(..key.bound.len()).ok_or_else(sql_error::invalid_row)?;
                    Ok(format!("ROW({})", resolver.render_expressions(table.oid(), items)?.join(", ")))
                };
                lines.push(format!("  Index Cond: ({} {} {})", row(fields)?, key.comparison.symbol(), row(values)?));
                append_filter(&mut lines, "  ", &terms);
                return finish_scan(lines, parent);
            }
        }
        if let Some(bound) = prefix {
            let index = index.ok_or_else(sql_error::invalid_row)?;
            let field = table.codec().columns().iter().find(|c| c.id == index.column).ok_or_else(sql_error::invalid_row)?;
            let column = sql_types::postgres::identifier::quote(String::from_utf8(field.name.clone())?);
            let literal = |value: &values::ScalarValue| -> error::Result<String> {
                let bytes = value.as_bytes().ok().flatten().ok_or_else(sql_error::invalid_row)?;
                Ok(format!("'{}'::text", String::from_utf8(bytes.to_vec())?.replace('\'', "''")))
            };
            let bounds = match bound.as_slice() {
                [v] => format!("({column} = {})", literal(v)?),
                [lo, hi] => format!("(({column} >= {}) AND ({column} < {}))", literal(lo)?, literal(hi)?),
                _ => return Err(sql_error::invalid_row()),
            };
            lines.push(format!("  Index Cond: {bounds}"));
        } else {
            lines.push(format!("  Index Cond: {condition}"));
        }
        let required = if index.is_some_and(|i| i.partial) { resolver.index_predicate(*oid)? } else { None };
        let residual = terms.iter().enumerate().filter(|(i, _)| (prefix.is_some() || *i != slot) &&
            (*i >= base_count || !matches!(&required, Some(Expr::Predicate(p)) if p.as_ref() == &filters[*i])))
            .map(|(_, term)| term.as_str()).collect::<Vec<_>>();
        if !residual.is_empty() {
            lines.push(format!("  Filter: {}", residual.join(" AND ")));
        }
        return finish_scan(lines, plan.tuple_scan().and_then(|(_, _, _, parent)| parent));
    } else if let Some((scan, index, key, parent)) = plan.tuple_scan() {
        let root = access.resolve(scan)?;
        let binding = access.binding(scan)?;
        let mut leaves = binding.leaves();
        let (Some((_, leaf)), None) = (leaves.next(), leaves.next()) else { return Err(sql_error::invalid_row()) };
        let mut relation = sql_types::postgres::identifier::quote(leaf.name.clone());
        if leaf.oid() != root.oid() || alias.as_ref().is_some_and(|name| *name != root.name) {
            relation.push(' ');
            relation.push_str(&sql_types::postgres::identifier::quote(alias.clone().unwrap_or_else(|| root.name.clone())));
        }
        let name = index_name(leaf, *index).ok_or_else(sql_error::invalid_row)?;
        let name = sql_types::postgres::identifier::quote(std::str::from_utf8(name)?.to_owned());
        let terms = terms?;
        let (bounds, outer) = terms.split_at(base_count);
        let filters = &filters[..base_count];
        let (condition, residual) = match filters {
            [Predicate::Compare { left: column @ Expr::Column(_), right: Expr::SignedInteger { .. }, .. }]
            | [Predicate::Compare { right: column @ Expr::Column(_), left: Expr::SignedInteger { .. }, .. }]
                if matches!(key.heap, Some(executor::plan::HeapFetch::Member { position: 0, covered: true }))
                    && key.comparison == query::Comparison::Eq && key.bound.len() == 1 =>
            {
                let field = resolver.render_expressions(root.oid(), std::slice::from_ref(column))?
                    .pop().ok_or_else(sql_error::invalid_row)?;
                let value = key.bound[0].as_i64().ok().flatten().ok_or_else(sql_error::invalid_row)?;
                (format!("({field} = {value})"), outer)
            }
            [Predicate::Compare {
                left: Expr::Call { function: Function::Record, operands: fields, .. },
                right: Expr::Call { function: Function::Record, operands: values, .. }, ..
            }] => {
                let width = key.bound.len();
                let row = |items: &[Expr]| -> error::Result<String> {
                    let items = items.get(..width).ok_or_else(sql_error::invalid_row)?;
                    Ok(format!("ROW({})", resolver.render_expressions(root.oid(), items)?.join(", ")))
                };
                (format!("({} {} {})", row(fields)?, key.comparison.symbol(), row(values)?), terms.as_slice())
            }
            _ => (format!("({})", bounds.join(" AND ")), outer),
        };
        let indent = "  ";
        if key.bitmap {
            lines.push(format!("Bitmap Heap Scan on {relation}"));
            let mut condition = condition;
            let mut residual = residual;
            if matches!(key.heap, Some(executor::plan::HeapFetch::BitmapPoints)) {
                let slot = filters.iter().position(|p| matches!(p, Predicate::Truth(Expr::Call {
                    function: query::Function::ArrayComparison { all: false, .. }, ..
                }))).ok_or_else(sql_error::invalid_row)?;
                condition = terms.get(slot).ok_or_else(sql_error::invalid_row)?.clone();
                lines.push(format!("{indent}Recheck Cond: {condition}"));
                residual = &[];
                let other = terms.iter().enumerate().filter(|(i, _)| *i != slot)
                    .map(|(_, text)| text.as_str()).collect::<Vec<_>>();
                match other.as_slice() {
                    [] => {}
                    [test] => lines.push(format!("{indent}Filter: {test}")),
                    _ => lines.push(format!("{indent}Filter: ({})", other.join(" AND "))),
                }
            } else {
                let index = leaf.indexes().iter().find(|i| i.oid == *index)
                    .ok_or_else(sql_error::invalid_row)?;
                let encoding = leaf.index_target(index.oid)?.encoding;
                if matches!(encoding, row_store::IndexEncoding::IntArray | row_store::IndexEncoding::TextPrefix | row_store::IndexEncoding::TextRange) {
                    let probe = filters.first().and_then(crate::rows::bitmap_probe).ok_or_else(sql_error::invalid_row)?;
                    let field = resolver.render_expressions(root.oid(), std::slice::from_ref(probe.field))?
                        .pop().ok_or_else(sql_error::invalid_row)?;
                    let (operator, ty) = if probe.array { ("@>", "integer[]") } else { ("=", "text") };
                    let value = probe.literal.replace(char::from(39), "''");
                    condition = format!("({field} {operator} '{value}'::{ty})");
                    lines.push(format!("{indent}Recheck Cond: {condition}"));
                } else if encoding == row_store::IndexEncoding::Trigram {
                    let (slot, _) = crate::rows::trigram_probe(resolver, index, filters)?
                        .ok_or_else(sql_error::invalid_row)?;
                    condition.clone_from(&terms[slot]);
                    lines.push(format!("{indent}Recheck Cond: {condition}"));
                    residual = &[];
                    let other = terms.iter().enumerate().filter(|(i, _)| *i != slot)
                        .map(|(_, text)| text.as_str()).collect::<Vec<_>>();
                    if !other.is_empty() {
                        lines.push(format!("{indent}Filter: {}", other.join(" AND ")));
                    }
                } else if encoding == row_store::IndexEncoding::Signed {
                    let [bound] = key.bound.as_slice() else { return Err(sql_error::invalid_row()) };
                    let value = bound.as_i64().map_err(|_| sql_error::invalid_row())?.ok_or_else(sql_error::invalid_row)?;
                    let slot = filters.iter().position(|p| crate::rows::signed_bound(p)
                        == Some((index.column, key.comparison, value)))
                        .ok_or_else(sql_error::invalid_row)?;
                    condition = terms.get(slot).ok_or_else(sql_error::invalid_row)?.clone();
                    lines.push(format!("{indent}Recheck Cond: {condition}"));
                    residual = &[];
                    let other = terms.iter().enumerate().filter(|(i, _)| *i != slot)
                        .map(|(_, text)| text.as_str()).collect::<Vec<_>>();
                    if !other.is_empty() {
                        lines.push(format!("{indent}Filter: {}", other.join(" AND ")));
                    }
                } else if matches!(encoding, row_store::IndexEncoding::JsonbPath | row_store::IndexEncoding::JsonbOps) {
                    if let Some((slot, probe, _)) = crate::rows::jsonb_probe(resolver, index, encoding, filters)?
                    {
                        let column = resolver.render_expressions(root.oid(), std::slice::from_ref(probe.field))?
                            .pop().ok_or_else(sql_error::invalid_row)?;
                        let document = format!("'{}'::{}", probe.document.replace('\'', "''"), probe.ty);
                        condition = format!("({column} {} {document})", probe.operator);
                        let recheck = if probe.reversed {
                            format!("({document} <@ {column})")
                        } else {
                            condition.clone()
                        };
                        lines.push(format!("{indent}Recheck Cond: {recheck}"));
                        residual = &[];
                        let other = terms.iter().enumerate().filter(|(i, _)| *i != slot)
                            .map(|(_, text)| text.as_str()).collect::<Vec<_>>();
                        if !other.is_empty() {
                            lines.push(format!("{indent}Filter: {}", other.join(" AND ")));
                        }
                    }
                }
            }
            append_filter(&mut lines, indent, residual);
            lines.push(format!("{indent}->  Bitmap Index Scan on {name}"));
            lines.push(format!("{indent}      Index Cond: {condition}"));
        } else {
            lines.push(format!("Index Only Scan using {name} on {relation}"));
            if !key.bound.is_empty() {
                lines.push(format!("{indent}Index Cond: {condition}"));
            }
            append_filter(&mut lines, indent, residual);
        }
        return finish_scan(lines, parent);
    } else if let Some((scan, method)) = plan.table_scan()
        .map(|(scan, path)| (scan, primary_scan_kind(path)))
        .or_else(|| plan.locked_sequential_scan().map(|scan| (scan, "Seq Scan")))
        .filter(|(scan, _)| access.binding(scan).is_ok())
    {
        let root = access.resolve(scan)?;
        let range = alias.as_deref().unwrap_or(&root.name);
        let binding = access.binding(scan)?;
        let leaves: Vec<_> = binding.leaves().map(|(_, leaf)| leaf).collect();
        if leaves.is_empty() {
            lines.push("Result".to_owned());
            if !root.is_partitioned() {
                lines.push(format!("  Replaces: Scan on {}", sql_types::postgres::identifier::quote(range.to_owned())));
            }
            lines.push("  One-Time Filter: false".to_owned());
        }
        let append = leaves.len() > 1;
        if append {
            lines.push("Append".to_owned());
        }
        let mut terms = exposed_terms.unwrap_or(terms)?;
        // order_view_filters prepends eligible outer comparisons for key
        // selection. Present equal-cost scan restrictions inside out, while
        // preserving the physical slot order used above for index bounds.
        if pushed > 0 {
            terms[..base_count].rotate_left(pushed);
        }
        for (n, leaf) in leaves.into_iter().enumerate() {
            let name = sql_types::postgres::identifier::quote(leaf.name.clone());
            let name = match &output {
                Some(_) if leaf.is_temporary() => format!("pg_temp.{name}"),
                Some(o) => format!("{}.{name}", o.schema),
                None => name,
            };
            let label = if append {
                format!("{}_{}", range, n + 1)
            } else {
                range.to_owned()
            };
            let suffix = if label == leaf.name {
                String::new()
            } else {
                format!(" {}", sql_types::postgres::identifier::quote(label))
            };
            let prefix = if append { "  ->  " } else { "" };
            lines.push(format!("{prefix}{method} on {name}{suffix}"));
            if let Some(output) = &output {
                let indent = if append { "        " } else { "  " };
                lines.push(format!("{indent}Output: {}", output.columns.join(", ")));
            }
            append_filter(&mut lines, if append { "        " } else { "  " }, &terms);
        }
        if plan.locked_sequential_scan().is_some() {
            for (i,line) in lines.iter_mut().enumerate() {
                line.insert_str(0, if i==0 { "  ->  " } else { "      " });
            }
            lines.insert(0,"LockRows".to_owned());
        }
        return finish_scan(lines, None);
    } else if let Some(rendered) = relational.and_then(|terms| terms.render(access, plan.root()))
        .or_else(|| partition_pairs.and_then(|labels| labels.render(access, plan.root())))
        .or_else(|| loops.and_then(|labels| labels.render(access, plan.root())))
        .or_else(|| joins.and_then(|labels| labels.render(access, plan.root()))) {
        lines = rendered;
    } else {
        return finish(raw_plan());
    }
    finish(lines)
}

fn append_filter(lines: &mut Vec<String>, indent: &str, terms: &[String]) {
    match terms {
        [] => {}
        [one] => lines.push(format!("{indent}Filter: {one}")),
        _ => lines.push(format!("{indent}Filter: ({})", terms.join(" AND "))),
    }
}

fn inline_child<'a>(q: &'a query::Query<'a>) -> Option<&'a query::Query<'a>> {
    use query::RangeTableEntry;
    match q.relations.as_slice() {
        [RangeTableEntry::View { query, .. } | RangeTableEntry::Derived { query, .. }] => Some(query),
        [RangeTableEntry::CommonTable { reference, .. }] if reference.levels == 0 =>
            Some(&q.common_tables.get(reference.index)?.query),
        _ => None,
    }
}

struct NestedScan<'a> {
    base: &'a query::Query<'a>,
    alias: Option<String>,
    range: String,
    filters: Vec<Predicate>,
    pushed: usize,
    barriers: Vec<Barrier>,
}

// Only the physical scan branches consume this description. At every
// projection substitute outer references once, then append the predicates
// already bound to that block. A view stores one-based attribute numbers,
// while derived tables and CTEs refer to zero-based output positions.
fn nested_scan<'a>(
    resolver: catalog::Resolver<'_, '_>, mut q: &'a query::Query<'a>, original_count: usize, verbose: bool,
) -> error::Result<Option<NestedScan<'a>>> {
    use query::{ColumnIdentity, RangeTableEntry};
    let Some(first) = inline_child(q) else { return Ok(None) };
    let direct_view = matches!(q.relations.as_slice(), [RangeTableEntry::View { .. }])
        && matches!(first.relations.as_slice(), [RangeTableEntry::Table(_)]);
    let mut barriers = Vec::new();
    let mut groups = Vec::new();
    let outer_count = q.filter.len();
    let mut filters = q.filter.iter().rev().cloned().collect::<Vec<_>>();
    while let Some(child) = inline_child(q) {
        if !q.subqueries.is_empty() || q.set.is_some() || q.grouping.is_some() {
            return Ok(None);
        }
        if !q.filter.is_empty() { groups.push(q.filter.len()); }
        // Keep a barrier's predicates in the scope above the child. Never
        // use a view label to choose the access method or the base relation.
        if let [entry @ RangeTableEntry::View { table, .. }] = q.relations.as_slice() {
            if !filters.is_empty() && resolver.security_barrier(table.id)? {
                let name = sql_types::postgres::identifier::quote(String::from_utf8(entry.visible_name().to_vec())?);
                let terms = filters.drain(..).rev().map(|p|
                    resolver.plan_term(None, q, &Expr::Predicate(Box::new(p)), true)
                ).collect::<Result<Vec<_>, _>>()?;
                let output = if verbose {
                    q.projection.iter().map(|t| resolver.plan_term(None, q, &t.expression, true))
                        .collect::<Result<Vec<_>, _>>()?
                } else { Vec::new() };
                barriers.push(Barrier { name, output, terms, groups: std::mem::take(&mut groups) });
            }
        }
        let mut valid = true;
        for predicate in &mut filters {
            predicate.substitute_columns(&mut |var, levels| {
                let slot = match var.identity {
                    ColumnIdentity::Catalog(id) => id.0.checked_sub(1).and_then(|i| usize::try_from(i).ok()),
                    ColumnIdentity::Output(index) => Some(index.0),
                    _ => None,
                };
                let target = slot.and_then(|i| child.projection.get(i))
                    .filter(|_| levels == 0 && var.relation.0 == 0);
                valid &= target.is_some();
                target.map(|t| t.expression.clone())
            });
        }
        if !valid { return Ok(None); }
        filters.extend(child.filter.iter().rev().cloned());
        q = child;
    }
    let [entry @ RangeTableEntry::Table(table)] = q.relations.as_slice() else { return Ok(None) };
    if barriers.is_empty() && filters.len() == outer_count {
        return Ok(None);
    }
    filters.reverse();
    let pushed = original_count.saturating_sub(outer_count);
    let pushed = if direct_view && pushed <= q.filter.len()
        && q.filter.iter().all(|p| matches!(p, Predicate::Compare { .. }) && p.is_immutable())
    {
        pushed
    } else {
        0
    };
    Ok(Some(NestedScan {
        base: q,
        alias: table.alias.as_deref().map(|name| String::from_utf8_lossy(name).into_owned()),
        range: String::from_utf8_lossy(entry.visible_name()).into_owned(),
        filters,
        pushed,
        barriers,
    }))
}

struct ScanOutput {
    schema: String,
    alias: Option<String>,
    columns: Vec<String>,
    conditions: Vec<Option<String>>,
    index_columns: Option<Vec<String>>,
}

fn describe_output(
    resolver: catalog::Resolver<'_, '_>,
    query: &query::Query<'_>,
    nested: bool,
    inline: bool,
) -> error::Result<Option<ScanOutput>> {
    use query::RangeTableEntry;
    use sql_types::postgres::identifier::quote;

    let [source] = query.relations.as_slice() else { return Ok(None) };
    let string = |s: &[u8]| String::from_utf8_lossy(s).into_owned();
    let (mut scan, projection, oid) = match source {
        RangeTableEntry::Table(table) => (ScanOutput {
            schema: quote(string(&table.schema)),
            alias: table.alias.as_deref().map(string),
            columns: Vec::new(),
            conditions: Vec::new(),
            index_columns: None,
        }, None, table.id),
        _ if inline || matches!(source, RangeTableEntry::View { .. }) => {
            let Some(child) = inline_child(query) else { return Ok(None) };
            let Some(mut scan) = describe_output(resolver, child, true, inline)? else { return Ok(None) };
            let columns = std::mem::take(&mut scan.columns);
            (scan, Some(columns), catalog::Oid::INVALID)
        }
        _ => return Ok(None),
    };
    let base = projection.is_none();
    let mut render = resolver.plan_renderer(query, oid, &quote(string(source.visible_name())), projection)?;
    if base {
        scan.conditions = query.filter.iter().map(|predicate| {
            let Predicate::Compare { left, operator, right, .. } = predicate else { return None };
            let mut operand = |expr: &Expr| {
                if expr.sql_type()?.builtin() == Some(Oid::BPCHAR) {
                    if let Some(bytes) = select::constant_value(expr).and_then(|v| v.into_bytes().ok()) {
                        let escaped = std::str::from_utf8(&bytes).ok()?.replace(char::from(39), "''");
                        return Some(format!("'{escaped}'::bpchar"));
                    }
                }
                render(expr).ok()
            };
            Some(format!("({} {} {})", operand(left)?, operator.operation()?.symbol(), operand(right)?))
        }).collect();
    }
    if base && !nested && query.projection.iter().all(|t| matches!(t.expression, Expr::Column(_))) {
        scan.index_columns = query.projection.iter()
            .map(|t| resolver.plan_term(None, query, &t.expression, false).ok()).collect();
    }
    for target in &query.projection {
        let expr = &target.expression;
        let column = match select::constant_value(expr).and_then(|v|v.as_i64().ok().flatten()) {
            Some(n) if expr.sql_type().and_then(|t| t.builtin()) == Some(Oid::BOOL) =>
                (n != 0).to_string(),
            Some(n) => n.to_string(),
            _ => render(expr)?,
        };
        scan.columns.push(column);
    }
    Ok(Some(scan))
}

pub(super) fn filter(
    resolver: catalog::Resolver<'_, '_>,
    query: &query::Query<'_>,
    range: &str,
    predicate: &Predicate,
) -> error::Result<String> {
    render_filter(resolver, query, Some(range), predicate, false)
}

fn render_filter(
    resolver: catalog::Resolver<'_, '_>,
    query: &query::Query<'_>,
    range: Option<&str>,
    predicate: &Predicate,
    qualified: bool,
) -> error::Result<String> {
    let expression = |value: &Expr| -> error::Result<String> {
        if let Expr::Call {
            function, return_type:result, ..
        } = value
        {
            if let Some(range) = range.filter(|_| matches!(function, Function::WholeRow(..))) {
                let ty = resolver.format_type(result.oid(), None)?;
                let range = sql_types::postgres::identifier::quote(range.to_owned());
                return Ok(format!("({range}.*)::{ty}"));
            }
            if (matches!(function, Function::Record | Function::RecordLiteral) && result.is_composite())
                || (matches!(function, Function::ArrayConstructor) && result.record_element().is_some())
            {
                if let Some(data)=select::constant_value(value).and_then(|v|v.into_bytes().ok()) {
                    let ty = resolver.format_type(result.oid(), None)?;
                    let raw = std::str::from_utf8(&data).map_err(|_| sql_error::invalid_row())?;
                    return Ok(format!("'{}'::{ty}", raw.replace('\'', "''")));
                }
            }
        }
        if range.is_some() {
            Ok(resolver.plan_filter(query, value)?)
        } else {
            Ok(resolver.plan_term(None, query, value, qualified)?)
        }
    };
    if let Some((field, pattern)) = crate::rows::regex_probe(predicate) {
        return Ok(format!("({} ~ '{}'::text)", expression(field)?, pattern.replace('\'', "''")));
    }
    match predicate {
        Predicate::Compare {
            left,
            right,
            operator,
            ..
        } => {
            let mut rhs = expression(right)?;
            if matches!(right, Expr::Literal(_)) && left.sql_type().and_then(|t| t.builtin()) == Some(Oid::NAME) {
                rhs.push_str("::name");
            }
            Ok(format!("({} {} {rhs})", expression(left)?, operator.operation().ok_or_else(sql_error::unsupported)?.symbol()))
        }
        Predicate::Truth(Expr::Call {function:Function::ArrayComparison { procedure, all }, operands,..})
            if matches!(operands.get(1), Some(Expr::Literal(l)) if l.return_type.oid().is_true_array()) => {
            let op = procedure.operator.and_then(sql_types::postgres::builtins::operator)
                .ok_or_else(sql_error::unsupported)?;
            let q = if *all { "ALL" } else { "ANY" };
            let subject = resolver.plan_term(None, query, &operands[0], false)?;
            let ty = resolver.format_type(operands[1].return_type().oid(), None)?;
            Ok(format!("({subject} {} {q} ({}::{ty}))", op.name.symbol(), expression(&operands[1])?))
        }
        Predicate::Truth(Expr::Call {function,operands,..}) if operands.len()==2
            && operands[0].sql_type().is_some_and(|t|t.is_composite()) => {
            let (procedure,quantifier) = match function {
                Function::Procedure(p) => (p,None),
                Function::ArrayComparison{procedure,all} => (procedure,Some(if *all{"ALL"}else{"ANY"})),
                _=>return expression(&Expr::Predicate(Box::new(predicate.clone()))),
            };
            let Some(op) = procedure.operator.and_then(sql_types::postgres::builtins::operator) else {
                return expression(&Expr::Predicate(Box::new(predicate.clone())));
            };
            let mut right=expression(&operands[1])?;
            if let Some(q)=quantifier {right=format!("{q} ({right})");}
            Ok(format!("({} {} {right})",expression(&operands[0])?,op.name.symbol()))
        }
        other => expression(&Expr::Predicate(Box::new(other.clone()))),
    }
}

/// A DO ALSO delete joins the original scan to the rule target. Equality
/// with OLD propagates a constant into the inner scan's filter.
fn describe_delete(access: &Access<'_>, query: crate::QuerySource<'_>, types: Parameters<'_>) -> error::Result<Vec<String>> {
    use sql_types::postgres::identifier::quote;
    let plan = super::compile_write(access, crate::WriteSource {
        node: query.node, source: query.source, settings: query.settings,
    }, types)?;
    let table = access.resolve(plan.table.stored()?)?;
    let name = quote(table.name.clone());
    let key = plan.delete_key.ok_or_else(sql_error::unsupported)?;
    let column = |table: &catalog::Relation, id: u64| -> error::Result<String> {
        let c = table.codec().columns().iter().find(|c| c.id == id).ok_or_else(sql_error::invalid_row)?;
        Ok(quote(String::from_utf8(c.name.clone())?))
    };
    let field = column(&table, key.column)?;
    let (scan, condition) = if let Some((index, _)) = key.index(&table) {
        (format!("Index Scan using {} on {name}", quote(String::from_utf8(index.to_vec())?)), "Index Cond")
    } else {
        (format!("Seq Scan on {name}"), "Filter")
    };
    let filter = format!("{condition}: ({field} = {})", key.value);
    let mut lines = Vec::new();
    for rule in access.resolver()?.row_rules(table.oid(), catalog::TriggerEvent::Delete)? {
        let target = rule.target.ok_or_else(sql_error::invalid_row)?;
        let dest = access.rule_target(&target, true)?;
        let [(true, Expr::Column(query::ColumnRef::Column(var)))] = rule.fields.as_slice() else {
            return Err(sql_error::unsupported());
        };
        if var.catalog_id().map(|id| id.0) != Some(key.column) { return Err(sql_error::unsupported()); }
        let inner = quote(dest.name.clone());
        let attribute = column(&dest, target.columns[0])?;
        lines.extend([
            format!("Delete on {inner}"),
            "  ->  Nested Loop".into(),
            format!("        ->  {scan}"),
            format!("              {filter}"),
            format!("        ->  Seq Scan on {inner}"),
            format!("              Filter: ({attribute} = {})", key.value),
            String::new(),
        ]);
    }
    lines.extend([format!("Delete on {name}"),format!("  ->  {scan}"),format!("        {filter}")]);
    Ok(lines)
}
