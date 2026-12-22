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

//! Report the surviving member of an inheritance scan for a constant
//! MERGE probe. Inspect the executed binding, including constraint exclusion.
use super::*;
use executor::plan::{
    Inner, JoinMethod, JoinOutput, PhysicalNode, PrimaryKeySelection, PrimaryScan, ScanAccess,
};

pub(super) fn describe(
    access: &Access<'_>,
    table: &Relation,
    plan: &WritePlan,
    verbose: bool,
) -> Option<Tree> {
    let (alias, terms) = plan.join.as_ref()?.singleton.as_ref()?;
    let mut input = plan.source.as_ref()?.root();
    while let Some(child) = input.unary_input() {
        input = child;
    }
    let PhysicalNode::Join {
        inner: Inner::Query(scan),
        method: JoinMethod::NestedLoop { probe: None },
        condition,
        ..
    } = input
    else {
        return None;
    };
    if !matches!(condition.output, JoinOutput::PreserveLeft { .. })
        || !condition.predicates.is_empty()
        || !condition.on_probes.is_empty()
    {
        return None;
    }
    let PhysicalNode::Filter { input, predicates } = &scan.root else { return None };
    let PhysicalNode::Scan {
        table: id,
        access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
    } = input.as_ref() else { return None };
    if terms.len() != predicates.len() {
        return None;
    }
    let binding = access.binding(id).ok()?;
    if !binding.table.has_descendants() || binding.table.oid() != table.oid() {
        return None;
    }
    let mut leaves = binding.leaves();
    let (_, leaf) = leaves.next()?;
    if leaves.next().is_some() {
        return None;
    }
    let base = ident(alias).ok()?;
    let range = quote(format!("{}_1", std::str::from_utf8(alias).ok()?));
    let mut label = relation(table, verbose);
    if alias != table.name.as_bytes() {
        label.push(' ');
        label.push_str(&base);
    }
    let mut root = Tree::node(format!("Merge on {label}"));
    let member = format!("{} {range}", relation(leaf, verbose));
    root.detail(format!("Merge on {member}"));
    let mut join = Tree::node("Nested Loop Left Join");
    join.child(Tree::node("Result"));
    let mut scan = Tree::node(format!("Seq Scan on {member}"));
    let filters = terms
        .iter()
        .map(|p| {
            let Predicate::Compare {
                left: Expr::Column(ColumnRef::Column(var)),
                right,
                ..
            } = p
            else {
                return None;
            };
            let id = var.catalog_id()?.0;
            let column = table.codec().columns().iter().find(|c| c.id == id)?;
            let name = ident(&column.name).ok()?;
            let name = if verbose {
                qualified(&range, name)
            } else {
                name
            };
            let ty = var.column_type.sql_type.builtin()?;
            let text = scalar::diagnostic_value(&crate::select::constant_value(right)?, ty).ok()?;
            let value = match ty {
                sql_types::Oid::DATE => {
                    let variables::Value::Text(style) =
                        access.settings?.1.get(variables::Key::DateStyle)?
                    else {
                        return None;
                    };
                    format!(
                        "'{}'::date",
                        sql_types::postgres::DateStyle::parse(style).format(text)
                    )
                }
                sql_types::Oid::INT4 => text,
                _ => return None,
            };
            Some(format!("({name} = {value})"))
        })
        .collect::<Option<Vec<_>>>()?;
    scan.detail(format!("Filter: {}", and(&filters)));
    join.child(scan);
    root.child(join);
    Some(root)
}
