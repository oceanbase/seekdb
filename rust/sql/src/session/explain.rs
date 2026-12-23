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
mod joins;
mod transition;
use super::{parallel::Mode, Access, Oid, Parameters, QueryRows};
use crate::{select, system_view};
use query::{Expr, Function, Predicate};
mod sources;

pub(super) fn columns() -> Vec<crate::SelectColumn> {
    vec![system_view::column(b"QUERY PLAN", Oid::TEXT)]
}

pub(super) fn describe(
    access: &Access<'_>,
    query: crate::QuerySource<'_>,
    types: Parameters<'_>,
    verbose: bool,
) -> error::Result<QueryRows> {
    let resolver = access.resolver()?;
    let analyzed = select::analyze_select(
        resolver,
        b"",
        query,
        select::SelectPurpose::Execute(types),
        || Ok(access),
    )?;
    let mut description = None;
    let mut join = None;
    let mut projection = Vec::new();
    let mut transition = None;
    let mut sources = None;
    let plan = select::plan_observing_rewrite(resolver, analyzed, |expanded, inputs| {
        join = inputs;
        description = describe_scan(expanded, verbose);
        sources = sources::describe(resolver, expanded, verbose);
        if let Some(tables) = &access.transitions {
            transition = transition::Output::bind(expanded, tables.columns());
        }
        if verbose && select::scalar_function_safety(expanded).is_some() {
            projection.extend(expanded.projection.iter().map(|target| target.expression.clone()));
        }
        Ok(())
    })?;
    let mut lines = Vec::new();
    if let (Some(join), Some((index, hash))) = (join, plan.join_path()) {
        lines = joins::render(access, &join, index.copied(), hash)?;
    } else if let Some(output) = transition.and_then(|output| output.describe(&plan, verbose)) {
        lines = output;
    } else if plan.scalar_safety.is_some() {
        lines = scalar_result(resolver, Mode::for_plan(access, &plan), &projection)?;
    } else if let (Some((scan, index, key, limit)), Some(desc)) = (plan.tuple_scan(), &description) {
        let root = access.resolve(scan)?;
        let relation = sql_types::postgres::identifier::quote(root.name.clone());
        let index = root.indexes().iter().find(|i| i.oid == *index).ok_or_else(sql_error::invalid_row)?;
        let name = sql_types::postgres::identifier::quote(String::from_utf8(index.name.clone())?);
        let range = desc.alias.as_deref().unwrap_or(&root.name);
        // Only the innermost block can supply index bounds. Outer filters
        // apply to the projected rows even when the scan uses an index.
        let (filters, outer) = desc.filters.split_at(desc.base_filters);
        let (condition, residual) = match filters {
            [Predicate::Compare {
                left: Expr::Call { function: Function::Record, operands: fields, .. },
                right: Expr::Call { function: Function::Record, operands: values, .. }, ..
            }] => {
                let width = key.bound.len();
                let row = |items: &[Expr]| -> error::Result<String> {
                    let items = items.get(..width).ok_or_else(sql_error::invalid_row)?;
                    Ok(format!("ROW({})", resolver.render_expressions(root.oid(), items)?.join(", ")))
                };
                (format!("({} {} {})", row(fields)?, key.comparison.symbol(), row(values)?), desc.filters.as_slice())
            }
            _ => {
                let terms = filters.iter().map(|p| filter(resolver, root.oid(), range, p))
                    .collect::<error::Result<Vec<_>>>()?;
                (format!("({})", terms.join(" AND ")), outer)
            }
        };
        let residual = render_filters(resolver, root.oid(), range, residual)?;
        let (prefix, indent) = if limit {
            lines.push("Limit".to_owned());
            ("  ->  ", "        ")
        } else { ("", "  ") };
        if key.bitmap {
            lines.push(format!("{prefix}Bitmap Heap Scan on {relation}"));
            if let Some(term) = residual { lines.push(format!("{indent}Filter: {term}")); }
            lines.push(format!("{indent}->  Bitmap Index Scan on {name}"));
            lines.push(format!("{indent}      Index Cond: {condition}"));
        } else {
            lines.push(format!("{prefix}Index Only Scan using {name} on {relation}"));
            lines.push(format!("{indent}Index Cond: {condition}"));
            if let Some(term) = residual { lines.push(format!("{indent}Filter: {term}")); }
        }
    } else if let (Some(scan), Some(desc)) =
        (plan.sequential_scan().filter(|s| access.binding(s).is_ok()), &description)
    {
        let root = access.resolve(scan)?;
        let range = desc.alias.as_deref().unwrap_or(&root.name);
        let binding = access.binding(scan)?;
        let leaves: Vec<_> = binding.leaves().map(|(_, leaf)| leaf).collect();
        if leaves.is_empty() {
            lines.push("Result".to_owned());
            lines.push("  One-Time Filter: false".to_owned());
        }
        let output = if verbose {
            Some(desc.output(resolver, root.oid(), range)?)
        } else {
            None
        };
        let condition = render_filters(resolver, root.oid(), range, &desc.filters)?;
        let append = leaves.len() > 1;
        if append {
            lines.push("Append".to_owned());
        }
        for (n, leaf) in leaves.into_iter().enumerate() {
            let name = sql_types::postgres::identifier::quote(leaf.name.clone());
            let name = match &output {
                Some(_) => format!("{}.{name}", desc.schema),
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
            lines.push(format!("{prefix}Seq Scan on {name}{suffix}"));
            if let Some(output) = &output {
                let indent = if append { "        " } else { "  " };
                lines.push(format!("{indent}Output: {}", output.join(", ")));
            }
            if let Some(condition) = &condition {
                let indent = if append { "        " } else { "  " };
                lines.push(format!("{indent}Filter: {condition}"));
            }
        }
    } else if let Some(rendered) = sources.and_then(|s| s.render(plan.root())) {
        lines = rendered;
    } else {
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
                    .flat_map(|b| b.table.indexes())
                    .find(|i| i.oid == *id)
                    .map_or(b"<unknown>", |index| index.name.as_slice())
            },
        );
        lines.extend(text.lines().map(str::to_owned));
    }
    Ok((
        columns(),
        lines
            .into_iter()
            .map(|s| vec![system_view::text(s)])
            .collect(),
    ))
}

fn scalar_result(
    resolver: catalog::Resolver<'_, '_>, mode: Mode, projection: &[Expr],
) -> error::Result<Vec<String>> {
    let gather = mode == Mode::SingleCopy { invisible: false };
    let mut lines = Vec::new();
    let mut output = Vec::new();
    let mut parent = Vec::new();
    if !projection.is_empty() {
        let mut render = resolver.plan_renderer(Oid::INVALID, "", Some(Vec::new()))?;
        for expression in projection {
            let text = render(expression)?;
            if gather {
                parent.push(if matches!(expression, Expr::Call { .. }) {
                    format!("({text})")
                } else {
                    text.clone()
                });
            }
            output.push(text);
        }
    }
    let indent = if gather {
        lines.push("Gather".into());
        if !parent.is_empty() {
            lines.push(format!("  Output: {}", parent.join(", ")));
        }
        lines.push("  Workers Planned: 1".into());
        lines.push("  Single Copy: true".into());
        lines.push("  ->  Result".into());
        "        "
    } else {
        lines.push("Result".into());
        "  "
    };
    if !output.is_empty() {
        lines.push(format!("{indent}Output: {}", output.join(", ")));
    }
    Ok(lines)
}

struct ScanDescription {
    schema: String,
    alias: Option<String>,
    projections: Vec<Vec<Expr>>,
    filters: Vec<Predicate>,
    base_filters: usize,
}

// The scan format folds consecutive projections and filters into one node.
// Translate outer references through each projection before adding that
// block's own predicates, which already refer to its input.
fn describe_scan(mut query: &query::Query<'_>, verbose: bool) -> Option<ScanDescription> {
    use query::{ColumnIdentity, RangeTableEntry};

    let mut projections = Vec::new();
    let mut filters = Vec::new();
    loop {
        let [source] = query.relations.as_slice() else { return None };
        if verbose {
            projections.push(query.projection.iter().map(|t| t.expression.clone()).collect());
        }
        filters.extend(query.filter.iter().rev().cloned());
        let child = match source {
            RangeTableEntry::Table(table) => {
                filters.reverse();
                let string = |s: &[u8]| String::from_utf8_lossy(s).into_owned();
                return Some(ScanDescription {
                    schema: sql_types::postgres::identifier::quote(string(&table.schema)),
                    alias: table.alias.as_deref().map(string),
                    projections,
                    filters,
                    base_filters: query.filter.len(),
                });
            }
            RangeTableEntry::View { query, .. } | RangeTableEntry::Derived { query, .. } => query.as_ref(),
            RangeTableEntry::CommonTable { reference, .. } if reference.levels == 0 =>
                &query.common_tables.get(reference.index)?.query,
            _ => return None,
        };
        let mut valid = true;
        let mut replace = |var: query::Var, levels: usize| {
            // View attribute numbers start at one. Derived tables and CTEs
            // use zero-based output ordinals.
            let slot = match var.identity {
                ColumnIdentity::Catalog(id) => id.0.checked_sub(1).map(|i| i as usize),
                ColumnIdentity::Output(index) => Some(index.0),
                ColumnIdentity::Attribute(_) => None,
            };
            let target = slot.and_then(|i| child.projection.get(i))
                .filter(|_| levels == 0 && var.relation.0 == 0);
            valid &= target.is_some();
            target.map(|t| t.expression.clone())
        };
        for predicate in &mut filters {
            predicate.substitute_columns(&mut replace);
        }
        if !valid { return None; }
        query = child;
    }
}

impl ScanDescription {
    fn output(&self, resolver: catalog::Resolver<'_, '_>, oid: catalog::Oid, range: &str)
        -> error::Result<Vec<String>>
    {
        let range = sql_types::postgres::identifier::quote(range.to_owned());
        let mut output = None;
        for projection in self.projections.iter().rev() {
            let mut render = resolver.plan_renderer(oid, &range, output)?;
            let mut columns = Vec::with_capacity(projection.len());
            for expr in projection {
                columns.push(match select::constant_value(expr).and_then(|v| v.as_i64().ok().flatten()) {
                    Some(n) if expr.sql_type().and_then(|t| t.builtin()) == Some(Oid::BOOL) =>
                        (n != 0).to_string(),
                    Some(n) => n.to_string(),
                    _ => render(expr)?,
                });
            }
            output = Some(columns);
        }
        output.ok_or_else(sql_error::invalid_row)
    }
}

fn render_filters(
    resolver: catalog::Resolver<'_, '_>,
    oid: catalog::Oid,
    range: &str,
    filters: &[Predicate],
) -> error::Result<Option<String>> {
    let terms = filters.iter().map(|p| filter(resolver, oid, range, p))
        .collect::<error::Result<Vec<_>>>()?;
    Ok(match terms.len() {
        0 => None,
        1 => terms.into_iter().next(),
        _ => Some(format!("({})", terms.join(" AND "))),
    })
}

fn filter(
    resolver: catalog::Resolver<'_, '_>,
    oid: catalog::Oid,
    range: &str,
    predicate: &Predicate,
) -> error::Result<String> {
    let expression = |value: &Expr| -> error::Result<String> {
        if let Expr::Call {
            function, return_type:result, ..
        } = value
        {
            if matches!(function, Function::WholeRow(_)) {
                let ty = resolver.format_type(result.oid(), None)?;
                let range = sql_types::postgres::identifier::quote(range.to_owned());
                return Ok(format!("({range}.*)::{ty}"));
            }
            if matches!(function, Function::Record | Function::RecordLiteral) && result.builtin().is_none() {
                if let Some(data)=select::constant_value(value).and_then(|v|v.into_bytes().ok()) {
                    let ty = resolver.format_type(result.oid(), None)?;
                    let raw = std::str::from_utf8(&data).map_err(|_| sql_error::invalid_row())?;
                    return Ok(format!("'{}'::{ty}", raw.replace('\'', "''")));
                }
            }
        }
        resolver
            .render_expressions(oid, std::slice::from_ref(value))?
            .pop()
            .ok_or_else(sql_error::invalid_row)
    };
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
        other => expression(&Expr::Predicate(Box::new(other.clone()))),
    }
}
