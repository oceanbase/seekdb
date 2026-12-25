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

//! Describe the join that supplies rows to an INSTEAD OF trigger.
use super::super::{physical::Runtime, Plan};
use super::{assigned_value, ident, quote, render, TriggerView, WritePlan};
use crate::rows::JoinedView;
use catalog::{Relation, Resolver};
use error::Result;
use query::Expr;
use std::collections::{BTreeMap, BTreeSet};

fn field(table: &Relation, name: &str, slot: usize) -> Result<String> {
    Ok(format!(
        "{}.{}",
        quote(name.to_owned()),
        ident(&table.codec().columns()[slot].name)?
    ))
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
    let stats = terms.view_join.as_ref().map(|s| s.borrow());
    // Joined views admit one storage leaf per input, including inherited targets.
    let io = |get: fn(&crate::session::ViewJoinMetrics) -> &Option<crate::write::ImageIo>| {
        get(stats.as_deref()?).as_ref()?.get(0)
    };
    let count = |get: fn(&crate::session::ViewJoinMetrics) -> (u64, u64)| {
        stats.as_ref().map_or(Runtime::NotRequested, |s| {
            let (loops, rows) = get(s);
            Runtime::observed(loops, rows, None)
        })
    };
    let output = |fields: Vec<String>| if verbose { fields } else { Vec::new() };
    let (a, b) = (&join.left, &join.right);
    let (l, r) = (&a.name, &b.name);
    let x = field(a, l, join.keys[0])?;
    let y = field(b, r, join.keys[1])?;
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
    let [mut left, mut right] = reads;
    let filters = terms
        .filter
        .iter()
        .map(|p| render(resolver, &attrs, &[], p))
        .collect::<Result<Vec<_>>>()?;
    let mut extras = super::row_identity(a, &quote(l.clone()))?;
    super::extend_fields(&mut left, extras.iter().cloned());
    extras.extend(super::row_identity(b, &quote(r.clone()))?);
    if join.inherited {
        left.push(format!("{}.tableoid", quote(l.clone())));
    }
    super::extend_fields(&mut right, super::row_identity(b, &quote(r.clone()))?);
    include(&mut right, y.clone());
    let (pushed, residual) = if join.filter.is_some() {
        (filters, Vec::new())
    } else {
        (Vec::new(), filters)
    };
    let scanned = stats.as_ref().map_or(Runtime::NotRequested, |read| {
        Runtime::observed(
            read.loops,
            read.read - read.removed,
            (!pushed.is_empty()).then_some(read.removed),
        )
    });
    let inner = Plan::view_scan(a, l, verbose, left, pushed, scanned, io(|m| &m.left_io));
    let outer = Plan::view_scan(
        b,
        r,
        verbose,
        right,
        vec![],
        count(|m| (m.loops, m.probes)),
        io(|m| &m.right_io),
    );
    let selected = stats.as_ref().map_or(Runtime::NotRequested, |_| {
        let images = terms.images.get();
        Runtime::observed(
            images.loops,
            images.rows,
            (!residual.is_empty()).then_some(images.removed),
        )
    });
    assignments.append(&mut extras);
    if join.inherited {
        assignments.push(format!("{}.tableoid", quote(l.clone())));
    }
    Ok(Plan::hash_inputs(
        outer,
        inner,
        (&y, &x),
        output(assignments),
        residual,
        count(|m| (m.loops, m.hashed)),
        selected,
    ))
}
