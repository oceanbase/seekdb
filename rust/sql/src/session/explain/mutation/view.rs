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
use super::{Tree, TriggerView, WritePlan, and, assigned_value, ident, quote, relation, render};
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
            quote(format!("{a}_1"))
        } else {
            quote(a.clone())
        };
        let mut left = quote(a.clone());
        let mut right = quote(b.clone());
        let mut source = right.clone();
        if let Some(action) = &join.action {
            left = quote(format!("{a}_{}", if join.inherited { 2 } else { 1 }));
            right = quote(format!("{b}_1"));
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
    Ok(format!("{name}.{}", ident(&table.codec().columns()[slot].name)?))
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
        let &(side, slot) = action.output.get((var.catalog_id()?.0 as usize).checked_sub(1)?)?;
        let name = if side == 1 {
            field(&join.right, &names.source, slot)
        } else if var.relation.0 == 0 {
            field(&join.left, &names.target, slot)
        } else {
            field(
                &join.left,
                &ident(query.relations.get(var.relation.0)?.visible_name()).ok()?,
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

fn output(tree: &mut Tree, verbose: bool, columns: &[String]) {
    if verbose && !columns.is_empty() {
        tree.detail(format!("Output: {}", columns.join(", ")));
    }
}

fn scan(table: &Relation, name: &str, columns: &[String], verbose: bool) -> Tree {
    let mut label = format!("Seq Scan on {}", relation(table, verbose));
    if name != quote(table.name.clone()) {
        label.push(' ');
        label.push_str(name);
    }
    let mut tree = Tree::node(label);
    output(&mut tree, verbose, columns);
    tree
}

fn hash_join(
    verbose: bool,
    columns: &[String],
    condition: (&str, &str),
    probe: Tree,
    build: Tree,
    build_columns: &[String],
) -> Tree {
    let mut hash = Tree::node("Hash");
    output(&mut hash, verbose, build_columns);
    hash.child(build);
    let mut node = Tree::node("Hash Join");
    output(&mut node, verbose, columns);
    node.detail(format!("Hash Cond: ({} = {})", condition.0, condition.1));
    node.child(probe);
    node.child(hash);
    node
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
) -> Result<Tree> {
    let terms = plan.target.terms.as_ref().ok_or_else(sql_error::invalid_row)?;
    let names = Ranges::new(join);
    let label = if join.action.is_some() {
        relation(&join.left, verbose)
    } else if verbose {
        let schema = if view.metadata.schema.starts_with(b"pg_temp_") {
            "pg_temp".into()
        } else {
            ident(&view.metadata.schema)?
        };
        format!("{schema}.{}", quote(view.name.clone()))
    } else {
        quote(view.name.clone())
    };
    let mut root = Tree::node(format!("Update on {label}"));
    output(&mut root, verbose, plan.output());
    let (a, b) = (&join.left, &join.right);
    let (l, r) = (&names.left, &names.right);
    let (build, probe) = if join.action.as_ref().is_some_and(|a| a.early_source.is_some()) {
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
        attrs.insert(col.id, if i == 0 { field(a, l, slot)? } else { field(b, r, slot)? });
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
        if join.inherited {
            root.detail(format!("Update on {label} {}", names.target));
        }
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
    let mut extras = super::row_identity(a, l)?;
    super::extend_fields(&mut left, extras.iter().cloned());
    extras.extend(super::row_identity(b, r)?);
    if join.action.is_some() {
        include(&mut left, x.clone());
    }
    if join.inherited {
        left.push(format!("{l}.tableoid"));
    }
    super::extend_fields(&mut right, super::row_identity(b, build)?);
    let early = join.action.as_ref().is_some_and(|a| a.early_source.is_some());
    if early {
        right.extend(returned.iter().cloned());
    }
    include(&mut right, y.clone());
    let mut inner = scan(a, l, &left, verbose);
    if join.filter.is_some() {
        inner.detail(format!("Filter: {}", and(&filters)));
    }
    let outer = scan(b, build, &right, verbose);
    let make_join = |columns: &[String]| {
        let mut node = hash_join(verbose, columns, (&y, &x), outer, inner, &left);
        if join.filter.is_none() && !filters.is_empty() {
            node.detail(format!("Join Filter: {}", and(&filters)));
        }
        node
    };
    if let Some(action) = &join.action {
        let input_key = if early {
            &y
        } else {
            &attrs[&view.metadata.columns[action.old_key].id]
        };
        let target = &names.target;
        let key = field(a, target, join.keys[0])?;
        let other = field(b, probe, join.keys[1])?;
        let mut target_cols = super::row_identity(a, target)?;
        if join.inherited {
            target_cols.retain(|field| *field != key);
            target_cols.splice(0..0, [key.clone(), format!("{target}.tableoid")]);
        } else {
            assignments.extend(target_cols.iter().cloned());
            include(&mut target_cols, key.clone());
        }
        let mut source_cols = super::row_identity(b, probe)?;
        if !early {
            source_cols.extend(returned.iter().cloned());
        }
        include(&mut source_cols, other.clone());
        let mut pair = target_cols.clone();
        pair.extend(source_cols.iter().cloned());
        let targets = hash_join(
            verbose,
            &pair,
            (&other, &key),
            scan(b, probe, &source_cols, verbose),
            scan(a, target, &target_cols, verbose),
            &target_cols,
        );
        let mut inputs = right.clone();
        inputs.extend(left.iter().cloned());
        let original = make_join(&inputs);
        assignments.extend(super::row_identity(b, &names.source)?);
        assignments.append(&mut extras);
        assignments.extend(returned);
        if join.inherited {
            assignments.extend(target_cols.into_iter().skip(1));
            assignments.push(format!("{l}.tableoid"));
        }
        root.child(hash_join(
            verbose,
            &assignments,
            (&key, input_key),
            targets,
            original,
            &inputs,
        ));
    } else {
        assignments.append(&mut extras);
        if join.inherited {
            assignments.push(format!("{l}.tableoid"));
        }
        root.child(make_join(&assignments));
    }
    Ok(root)
}
