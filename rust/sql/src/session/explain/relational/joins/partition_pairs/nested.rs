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

//! Trace a composite leaf lookup back through its computed outer tuple.
use super::*;
use executor::plan::{IndexSearch, ScanAccess};
use sql_types::Oid;
pub(super) mod associate;

fn join(left: Vec<String>, right: Vec<String>) -> Vec<String> {
    let mut lines = vec!["Nested Loop".into()];
    child(&mut lines, left);
    child(&mut lines, right);
    lines
}

pub(super) fn numbered(range: &Range, number: usize) -> Range {
    Range {
        schema: range.schema.clone(),
        alias: format!("{}_{number}", range.alias),
    }
}

pub(super) fn render(
    access: &Access<'_>,
    ranges: &[Range],
    number: usize,
    node: &Node,
) -> Option<Vec<String>> {
    let [target, base, driver] = ranges else {
        return None;
    };
    let (outer, inner, condition) = singleton::nested(node)?;
    if !condition.lateral || condition.output != JoinOutput::Matches {
        return None;
    }
    let (source, computed, lookup) = if condition.predicates.is_empty() {
        let (computed, lookup, c) = singleton::nested(inner)?;
        if !c.lateral || c.predicates.len() != 2 {
            return None;
        }
        (Some(outer), computed, lookup)
    } else {
        (None, outer, inner)
    };
    let Node::Scan {
        access:
            ScanAccess::Secondary {
                index: compound,
                key:
                    IndexSearch::OuterTuple {
                        slots,
                        covered: true,
                    },
            },
        ..
    } = lookup
    else {
        return None;
    };
    let (local, items) = singleton::items(computed)?;
    let Node::Filter { input, predicates } = local else {
        return None;
    };
    let [_, guard] = predicates.as_slice() else {
        return None;
    };
    let Kind::IsNotNull(nonnull) = guard.kind() else {
        return None;
    };
    let (feed, table, index, b) = match (source, project(input)) {
        (None, Node::IndexNestedLoopJoin(j)) => (
            j.outer.as_ref(),
            &j.inner.table,
            j.inner.index,
            j.outer_slot,
        ),
        (Some(feed), Node::BindOuter { input }) => {
            let Node::Scan {
                table,
                access:
                    ScanAccess::Secondary {
                        index,
                        key:
                            IndexSearch::Outer {
                                slot,
                                position: 0,
                                covered: false,
                            },
                    },
            } = input.as_ref()
            else {
                return None;
            };
            (feed, table, *index, *slot)
        }
        _ => return None,
    };
    let (first, value) = leaf(access, driver, number, feed, b.0)?;
    let driver = numbered(driver, number);
    let base = numbered(base, number);
    let target = numbered(target, number);
    let binding = access.binding(table).ok()?;
    let (_, leaf) = binding.leaves().next()?;
    let idx = leaf.logical_indexes().find(|i| i.oid == index)?;
    let name = quote(String::from_utf8(idx.name.to_vec()).ok()?);
    let relation = base.relation(access, table, false)?;
    let resolver = access.resolver().ok()?;
    let key = resolver.index_definition(index, 1, true).ok()??;
    let column = |slot: usize| {
        Some(quote(
            String::from_utf8(binding.table.codec().columns().get(slot)?.name.clone()).ok()?,
        ))
    };
    let check = column(nonnull.input_slot()?.0)?;
    let second = vec![
        format!("Index Scan using {name} on {relation}"),
        format!("  Index Cond: (({key} = {value}) AND ({check} IS NOT NULL))"),
    ];
    let width = scan_width(&binding.table);
    let field = |slot: usize| {
        if slot < width {
            Some(format!("{}.{}", quote(base.alias.clone()), column(slot)?))
        } else {
            Some(format!(
                "{}.{}",
                quote(driver.alias.clone()),
                ordered::input_name(access, feed, slot - width)?
            ))
        }
    };
    let mut conditions = vec![];
    for (i, slot) in slots.iter().enumerate() {
        let key = resolver
            .index_definition(*compound, i as i64 + 1, true)
            .ok()??;
        let term = match items.get(slot.0)? {
            ProjectionItem::Forward(id) => field(id.0)?,
            ProjectionItem::Compute { expr, .. } => {
                let label = probe::term(expr, &field)?;
                match expr.result_type().builtin() {
                    Some(Oid::VARCHAR) => format!("(({label}))::text"),
                    Some(Oid::TEXT) => format!("({label})"),
                    _ => return None,
                }
            }
            _ => return None,
        };
        conditions.push(format!("({key} = {term})"));
    }
    let last = vec![
        target.path(access, lookup, false)?,
        format!("  Index Cond: {}", conjunction(&conditions)),
    ];
    Some(if source.is_some() {
        join(first, join(second, last))
    } else {
        join(join(first, second), last)
    })
}
