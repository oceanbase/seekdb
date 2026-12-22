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

//! Describe the membership query preserved by an updatable view. The
//! executor parameterizes it over the candidate row. For EXPLAIN, retain
//! its original correlation and distinguish OLD visibility from NEW checks.
use super::*;
use query::{Function, RangeTableEntry};

fn alias(table: &Relation, range: &str) -> String {
    let name = relation(table, false);
    if range == name {
        name
    } else {
        format!("{name} {range}")
    }
}

pub(super) fn describe(
    resolver: Resolver<'_, '_>,
    plan: &WritePlan,
    table: &Relation,
    command: &str,
    verbose: bool,
) -> Result<Option<Tree>> {
    let views = &plan.target.views;
    let Some(view) = views.iter().find(|v| {
        v.filter.iter().any(|p| {
            matches!(
                p,
                Predicate::Truth(Expr::Call {
                    function: Function::ViewPredicate(_),
                    ..
                })
            )
        })
    }) else {
        return Ok(None);
    };
    let q = resolver.view_source(view.oid)?;
    let Some(index) = q.filter.iter().find_map(|p| match p {
        Predicate::Exists {
            query: Expr::Subquery { index, .. },
            negated: false,
        } => Some(*index),
        _ => None,
    }) else {
        return Ok(None);
    };
    let child = q.subqueries.get(index).ok_or_else(sql_error::invalid_row)?;
    let outer = ident(
        q.relations
            .first()
            .ok_or_else(sql_error::invalid_row)?
            .visible_name(),
    )?;
    let name = relation(table, false);
    let mut root = Tree::node(format!("{command} on {}", alias(table, &outer)));
    if child.relations.is_empty() && child.filter.is_empty() {
        let Some(rule) = views.first().and_then(|v| v.rule.as_ref()) else {
            return Ok(None);
        };
        let (dest, old) = rule.key.ok_or_else(sql_error::unsupported)?;
        let field = fields(table, &name)?
            .remove(&dest)
            .ok_or_else(sql_error::invalid_row)?;
        let source = views[0]
            .metadata
            .columns
            .iter()
            .find(|c| c.id == old)
            .ok_or_else(sql_error::invalid_row)?;
        let mut action = Tree::node(format!("{command} on {name}"));
        action.subplan("InitPlan exists_1", &Tree::node("Result"));
        let mut sub = Tree::node(format!("Subquery Scan on {outer}"));
        let mut gate = Tree::node("Result");
        gate.detail("One-Time Filter: (InitPlan exists_1).col1");
        gate.child(Tree::node(format!("Seq Scan on {name} {name}_1")));
        sub.child(gate);
        action.child(merge_join(
            &field,
            &qualified(&outer, ident(&source.name)?),
            Tree::node(format!("Seq Scan on {name}")),
            sub,
        ));
        return Ok(Some(action));
    }
    let [RangeTableEntry::Table(reference)] = child.relations.as_slice() else {
        return Ok(None);
    };
    let inner = resolver.stored_relation(reference)?.open_for_scan()?;
    let range = ident(child.relations[0].visible_name())?;
    let [
        Predicate::Compare {
            operator,
            left: Expr::Column(ColumnRef::Column(local)),
            right:
                Expr::OuterColumn {
                    value: ColumnRef::Column(parent),
                    levels: 1,
                },
            ..
        },
    ] = child.filter.as_slice()
    else {
        return Ok(None);
    };
    if codegen::key_comparison(*operator) != Some(Comparison::Eq) {
        return Ok(None);
    }
    let id = local.catalog_id().ok_or_else(sql_error::unsupported)?.0;
    let column = fields(&inner, "")?
        .remove(&id)
        .ok_or_else(sql_error::invalid_row)?;
    let field = fields(table, "")?
        .remove(&parent.catalog_id().ok_or_else(sql_error::unsupported)?.0)
        .ok_or_else(sql_error::invalid_row)?;
    if !plan.children.is_empty() {
        let probe = Correlation {
            inner: &inner,
            range: &range,
            column: &column,
            field: &field,
        };
        return inherited(resolver, plan, table, command, verbose, &q, probe).map(Some);
    }
    let insert = matches!(plan.target.kind, WriteKind::Insert);
    if insert {
        root.child(Tree::node("Result"));
    } else {
        let mut join = Tree::node("Hash Join");
        join.detail(format!("Hash Cond: ({outer}.{field} = {range}.{column})"));
        join.child(Tree::node(format!("Seq Scan on {}", alias(table, &outer))));
        let mut build = Tree::node("Hash");
        build.child(Tree::node(format!("Seq Scan on {}", alias(&inner, &range))));
        join.child(build);
        root.child(join);
    }
    if !plan.target.checks.is_empty() {
        let range = if insert { range } else { format!("{range}_1") };
        let label = alias(&inner, &range);
        let lookup = inner
            .indexes()
            .iter()
            .find(|i| i.column == id && !i.partial);
        let (mut scan, term) = if let Some(index) = lookup {
            (
                Tree::node(format!(
                    "Index Only Scan using {} on {label}",
                    ident(&index.name)?
                )),
                "Index Cond",
            )
        } else {
            (Tree::node(format!("Seq Scan on {label}")), "Filter")
        };
        scan.detail(format!("{term}: ({column} = {outer}.{field})"));
        root.subplan("SubPlan exists_1", &scan);
    }
    Ok(Some(root))
}

struct Correlation<'a> {
    inner: &'a Relation,
    range: &'a str,
    column: &'a str,
    field: &'a str,
}

fn inherited(
    resolver: Resolver<'_, '_>,
    plan: &WritePlan,
    table: &Relation,
    command: &str,
    verbose: bool,
    q: &query::Query<'_>,
    probe: Correlation<'_>,
) -> Result<Tree> {
    let Correlation {
        inner,
        range,
        column,
        field,
    } = probe;
    let terms = plan
        .target
        .terms
        .as_deref()
        .ok_or_else(sql_error::invalid_row)?;
    let name = relation(table, false);
    let attrs = fields(table, &name)?;
    let mut root = Tree::node(format!("{command} on {}", relation(table, verbose)));
    let mut result = Tree::node("Result");
    let mut output = Vec::new();
    for (_, value) in &terms.values {
        output.push(resolver.write_term(&name, &attrs, &[], value)?);
    }
    let mut append = Tree::node("Append");
    let mut filters = q
        .filter
        .iter()
        .filter(|p| !matches!(p, Predicate::Exists { .. }))
        .cloned()
        .collect::<Vec<_>>();
    filters.extend(
        terms
            .filter
            .iter()
            .filter(|p| crate::select::inexpensive_filter(p, true))
            .cloned(),
    );
    let family = resolver
        .relation(catalog::TableName {
            schema: &table.schema_name,
            table: &table.name,
        })?
        .ok_or_else(sql_error::invalid_row)?
        .open_for_scan()?;
    if verbose {
        output.push(format!("{name}.tableoid"));
        output.extend(row_identity(&family, &name)?);
        result.detail(format!("Output: {}", output.join(", ")));
    }
    for (i, member) in family.leaves().iter().enumerate() {
        let alias = format!("{name}_{}", i + 1);
        let label = format!("{} {alias}", relation(member, verbose));
        root.detail(format!("{command} on {label}"));
        // Bound expressions retain parent attribute IDs for all children.
        let names = fields(table, &alias)?;
        let mut scan = Scan::bind(resolver, table, label, &alias, &filters)?;
        if let Some(index) = &scan.index {
            let key = table
                .indexes()
                .iter()
                .find(|idx| idx.name == index.as_bytes())
                .ok_or_else(sql_error::invalid_row)?;
            let key_name = fields(table, "")?
                .remove(&key.column)
                .ok_or_else(sql_error::invalid_row)?;
            let child_names = fields(member, "")?;
            if let Some(idx) = member
                .indexes()
                .iter()
                .find(|idx| !idx.partial && child_names.get(&idx.column) == Some(&key_name))
            {
                scan.index = Some(ident(&idx.name)?);
                scan.equal = true;
            } else {
                scan.index = None;
                scan.filters.splice(..0, scan.keys.drain(..));
            }
        }
        scan.filters.push("EXISTS(SubPlan exists_1)".into());
        for p in terms
            .filter
            .iter()
            .filter(|p| !crate::select::inexpensive_filter(p, true))
        {
            scan.filters.push(render(resolver, &names, &[], p)?);
        }
        if verbose {
            for (id, field) in names {
                if terms
                    .values
                    .iter()
                    .any(|(_, expr)| expr.references_column(query::CatalogColumnId(id)))
                {
                    scan.output.push(field);
                }
            }
            scan.output.push(format!("{alias}.tableoid"));
            extend_fields(&mut scan.output, row_identity(member, &alias)?);
        }
        let mut scan = scan.tree();
        if i == 0 {
            let mut lookup = Tree::node("Append");
            for (j, child) in inner.leaves().iter().enumerate() {
                let sub = format!("{range}_{}", j + 1);
                let mut input =
                    Tree::node(format!("Seq Scan on {} {sub}", relation(child, verbose)));
                input.detail(format!("Filter: ({sub}.{column} = {alias}.{field})"));
                lookup.child(input);
            }
            scan.subplan("SubPlan exists_1", &lookup);
        }
        append.child(scan);
    }
    result.child(append);
    root.child(result);
    Ok(root)
}
