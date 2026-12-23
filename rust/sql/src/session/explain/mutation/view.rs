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

//! A joined view feeds either an INSTEAD OF trigger or an UPDATE FROM
//! action. Keep the action's range names separate from the view inputs.
use super::super::{physical::Runtime, Plan};
use super::{assigned_value, ident, quote, render, TriggerView, WritePlan};
use crate::rows::JoinedView;
use catalog::{Relation, Resolver};
use error::Result;
use query::{ColumnRef, Expr};
use std::collections::{BTreeMap, BTreeSet};

struct Ranges {
    target: String,
    source: String,
    left: String,
    right: String,
}

impl Ranges {
    fn new(join: &JoinedView) -> Self {
        let a = &join.left.name;
        let b = &join.right.name;
        let target = if join.inherited {
            format!("{a}_1")
        } else {
            a.clone()
        };
        let mut left = a.clone();
        let mut right = b.clone();
        let mut source = right.clone();
        if let Some(action) = &join.action {
            left = format!("{a}_{}", if join.inherited { 2 } else { 1 });
            right = format!("{b}_1");
            if action.early_source.is_none() {
                std::mem::swap(&mut right, &mut source);
            }
        }
        Self {
            target,
            source,
            left,
            right,
        }
    }
}

fn field(table: &Relation, name: &str, slot: usize) -> Result<String> {
    Ok(format!(
        "{}.{}",
        quote(name.to_owned()),
        ident(&table.codec().columns()[slot].name)?
    ))
}

// The same view attribute can refer to the target's OLD and NEW
// or to a single FROM field. Assign a display slot per reference.
pub(in crate::session) fn returning_term(
    resolver: Resolver<'_, '_>,
    query: &query::Query<'_>,
    expr: &Expr,
    join: &JoinedView,
) -> Result<String> {
    let action = join.action.as_ref().ok_or_else(sql_error::invalid_row)?;
    let names = Ranges::new(join);
    let mut expr = expr.clone();
    let mut fields = BTreeMap::new();
    expr.substitute_columns(&mut |mut var, level| {
        if level != 0 {
            return None;
        }
        let &(side, slot) = action
            .output
            .get((var.catalog_id()?.0 as usize).checked_sub(1)?)?;
        let name = if side == 1 {
            field(&join.right, &names.source, slot)
        } else if var.relation.0 == 0 {
            field(&join.left, &names.target, slot)
        } else {
            field(
                &join.left,
                std::str::from_utf8(query.relations.get(var.relation.0)?.visible_name()).ok()?,
                slot,
            )
        }
        .ok()?;
        let id = fields.len() as u64 + 1;
        fields.insert(id, name);
        var.identity = query::ColumnIdentity::Catalog(query::CatalogColumnId(id));
        Some(Expr::Column(ColumnRef::Column(var)))
    });
    Ok(resolver.write_term("", &fields, &[], &expr)?)
}

fn include(columns: &mut Vec<String>, field: String) {
    if !columns.contains(&field) {
        columns.push(field);
    }
}

pub(super) fn describe(
    resolver: Resolver<'_, '_>,
    plan: &WritePlan,
    view: &TriggerView,
    join: &JoinedView,
    verbose: bool,
) -> Result<Plan> {
    let terms = plan
        .target
        .terms
        .as_ref()
        .ok_or_else(sql_error::invalid_row)?;
    let names = Ranges::new(join);
    let stats = terms.view_join.as_ref().map(|s| s.borrow());
    let count = |get: fn(&crate::session::ViewJoinMetrics) -> (u64, u64)| {
        stats.as_ref().map_or(Runtime::NotRequested, |s| {
            let (loops, rows) = get(s);
            Runtime::observed(loops, rows, None)
        })
    };
    let output = |fields: Vec<String>| if verbose { fields } else { Vec::new() };
    let (a, b) = (&join.left, &join.right);
    let (l, r) = (&names.left, &names.right);
    let (build, probe) = if join
        .action
        .as_ref()
        .is_some_and(|a| a.early_source.is_some())
    {
        (&names.source, r)
    } else {
        (r, &names.source)
    };
    let x = field(a, l, join.keys[0])?;
    let y = field(b, build, join.keys[1])?;
    let mut attrs = BTreeMap::new();
    let mut sides = BTreeMap::new();
    for (col, &(i, slot)) in view.metadata.columns.iter().zip(&join.columns) {
        sides.insert(col.id, i);
        attrs.insert(
            col.id,
            if i == 0 {
                field(a, l, slot)?
            } else {
                field(b, r, slot)?
            },
        );
    }
    let mut updated = attrs.clone();
    for (id, expr) in &terms.values {
        let col = view
            .metadata
            .columns
            .iter()
            .find(|c| c.id == *id)
            .ok_or_else(sql_error::invalid_row)?;
        updated.insert(
            *id,
            assigned_value(resolver, "", &attrs, col.column_type.sql_type.oid(), expr)?,
        );
    }
    let mut reads = [Vec::new(), Vec::new()];
    let mut assignments = Vec::new();
    let mut record = |expr: &Expr| {
        let mut ids = BTreeSet::new();
        expr.read_columns(&mut ids);
        for id in ids {
            if let Some(&side) = sides.get(&id) {
                include(&mut reads[side], attrs[&id].clone());
            }
        }
    };
    let mut returned = Vec::new();
    if let Some(action) = &join.action {
        for (_, expr) in &action.expressions {
            assignments.push(resolver.write_term("", &updated, &[], expr)?);
            let mut bound = expr.clone();
            bound.substitute_columns(&mut |var, _| {
                let id = var.catalog_id()?.0;
                Some(terms.values.iter().find(|(c, _)| *c == id)?.1.clone())
            });
            record(&bound);
        }
        if join.filter.is_none() {
            for predicate in &terms.filter {
                record(&Expr::Predicate(Box::new(predicate.clone())));
            }
        }
        if join.columns[action.old_key] != (0, join.keys[0]) {
            let side = join.columns[action.old_key].0;
            include(
                &mut reads[side],
                attrs[&view.metadata.columns[action.old_key].id].clone(),
            );
        }
        if !plan.output().is_empty() {
            for &(i, slot) in &action.output {
                if i == 1 {
                    include(&mut returned, field(b, &names.source, slot)?);
                }
            }
        }
    } else {
        for (id, expr) in &terms.values {
            record(expr);
            assignments.push(updated[id].clone());
        }
        assignments.push(format!(
            "ROW({})",
            attrs.values().cloned().collect::<Vec<_>>().join(", ")
        ));
        for (id, value) in &attrs {
            include(&mut reads[sides[id]], value.clone());
        }
    }
    let [mut left, mut right] = reads;
    let filters = terms
        .filter
        .iter()
        .map(|p| render(resolver, &attrs, &[], p))
        .collect::<Result<Vec<_>>>()?;
    let mut extras = super::row_identity(a, &quote(l.clone()))?;
    super::extend_fields(&mut left, extras.iter().cloned());
    extras.extend(super::row_identity(b, &quote(r.clone()))?);
    if join.action.is_some() {
        include(&mut left, x.clone());
    }
    if join.inherited {
        left.push(format!("{}.tableoid", quote(l.clone())));
    }
    super::extend_fields(&mut right, super::row_identity(b, &quote(build.clone()))?);
    let early = join
        .action
        .as_ref()
        .is_some_and(|a| a.early_source.is_some());
    if early {
        right.extend(returned.iter().cloned());
    }
    include(&mut right, y.clone());
    let (pushed, residual) = if join.filter.is_some() {
        (filters, Vec::new())
    } else {
        (Vec::new(), filters)
    };
    let scanned = stats.as_ref().map_or(Runtime::NotRequested, |s| {
        let read = &s.original;
        Runtime::observed(
            read.loops,
            read.read - read.removed,
            (!pushed.is_empty()).then_some(read.removed),
        )
    });
    let mut inputs = right.clone();
    inputs.extend(left.iter().cloned());
    let inner = Plan::view_scan(a, l, verbose, left, pushed, scanned);
    let outer = Plan::view_scan(
        b,
        build,
        verbose,
        right,
        vec![],
        count(|m| (m.original.loops, m.original.probes)),
    );
    let selected = stats.as_ref().map_or(Runtime::NotRequested, |_| {
        let images = terms.images.get();
        Runtime::observed(
            images.loops,
            images.rows,
            (!residual.is_empty()).then_some(images.removed),
        )
    });
    let original = |columns| {
        Plan::hash_inputs(
            outer,
            inner,
            (&y, &x),
            output(columns),
            residual,
            count(|m| (m.original.loops, m.original.hashed)),
            selected,
        )
    };
    let Some(action) = &join.action else {
        assignments.append(&mut extras);
        if join.inherited {
            assignments.push(format!("{}.tableoid", quote(l.clone())));
        }
        return Ok(original(assignments));
    };
    let input_key = if early {
        &y
    } else {
        &attrs[&view.metadata.columns[action.old_key].id]
    };
    let target = &names.target;
    let key = field(a, target, join.keys[0])?;
    let other = field(b, probe, join.keys[1])?;
    let mut target_cols = super::row_identity(a, &quote(target.clone()))?;
    if join.inherited {
        target_cols.retain(|field| *field != key);
        target_cols.splice(
            0..0,
            [key.clone(), format!("{}.tableoid", quote(target.clone()))],
        );
    } else {
        assignments.extend(target_cols.iter().cloned());
        include(&mut target_cols, key.clone());
    }
    let mut source_cols = super::row_identity(b, &quote(probe.clone()))?;
    if !early {
        source_cols.extend(returned.iter().cloned());
    }
    include(&mut source_cols, other.clone());
    let mut pair = target_cols.clone();
    pair.extend(source_cols.iter().cloned());
    assignments.extend(super::row_identity(b, &quote(names.source.clone()))?);
    assignments.append(&mut extras);
    assignments.extend(returned);
    if join.inherited {
        assignments.extend(target_cols.iter().skip(1).cloned());
        assignments.push(format!("{}.tableoid", quote(l.clone())));
    }
    let targets = Plan::hash_inputs(
        Plan::view_scan(
            b,
            probe,
            verbose,
            source_cols,
            vec![],
            count(|m| (m.targets.loops, m.targets.probes)),
        ),
        Plan::view_scan(
            a,
            target,
            verbose,
            target_cols,
            vec![],
            count(|m| (m.targets.loops, m.targets.read)),
        ),
        (&other, &key),
        output(pair),
        vec![],
        count(|m| (m.targets.loops, m.targets.hashed)),
        count(|m| (m.targets.loops, m.targets.matches)),
    );
    Ok(Plan::hash_inputs(
        targets,
        original(inputs),
        (&key, input_key),
        output(assignments),
        vec![],
        count(|m| (m.original.loops, m.keys)),
        count(|m| (m.original.loops, m.candidates)),
    ))
}
