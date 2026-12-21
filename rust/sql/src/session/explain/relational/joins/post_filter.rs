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

//! A predicate above a left join applies to both matches and null-extended
//! rows. Follow any projected output back to its expression on the pair.
use super::super::quote;
use super::*;
use executor::plan::{IndexSearch, ScanAccess};

pub(in super::super) struct Labels {
    left: Range,
    right: Range,
    filters: Vec<String>,
}

fn computed(expr: &Expr) -> bool {
    matches!(expr, Expr::Case(_) | Expr::Coalesce { .. }) || expr.any_child(computed)
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        if q.filter.is_empty() || q.grouping.is_some() || !q.order.is_empty() || q.limit.is_some() {
            return None;
        }
        let join = match q.relations.as_slice() {
            [RangeTableEntry::Derived {
                query: child,
                lateral: false,
                ..
            }] if child.filter.is_empty()
                && (child.projection.iter().any(|p| computed(&p.expression))
                    || q.filter.iter().any(|p| p.any_child(computed))) =>
            {
                child.as_ref()
            }
            [_, _] if q.filter.iter().any(|p| p.any_child(computed)) => q,
            _ => return None,
        };
        let [left, right] = join.relations.as_slice() else {
            return None;
        };
        let Source::Join {
            kind: JoinKind::Left,
            conditions,
            ..
        } = join.sources.single_root()?
        else {
            return None;
        };
        let [query::Predicate::Compare { operator, .. }] = conditions.as_slice() else {
            return None;
        };
        if codegen::key_comparison(*operator) != Some(query::Comparison::Eq) {
            return None;
        }
        let filters = q
            .filter
            .iter()
            .map(|p| {
                let mut expression = Expr::Predicate(Box::new(p.clone()));
                if q.relations.len() == 1 {
                    expression.substitute_columns(&mut |v, level| {
                        let ColumnIdentity::Output(i) = v.identity else {
                            return None;
                        };
                        if level != 0 || v.relation.0 != 0 {
                            return None;
                        }
                        Some(join.projection.get(i.0)?.expression.clone())
                    });
                }
                r.plan_term(None, join, &expression, true).ok()
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            left: Range::new(left)?,
            right: Range::new(right)?,
            filters,
        })
    }
    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Filter { input, predicates } = node else {
            return None;
        };
        if predicates.len() != self.filters.len() {
            return None;
        }
        let (outer, slot, scan, key, condition) = match project(input) {
            Node::IndexNestedLoopJoin(join) => {
                let (name, field) = movable::index(access, &join.inner.table, join.inner.index)?;
                let table = self.right.relation(access, &join.inner.table, false)?;
                (
                    &*join.outer,
                    join.outer_slot,
                    format!("Index Scan using {name} on {table}"),
                    field,
                    &join.condition,
                )
            }
            node => {
                let (outer, inner, c) = singleton::nested(node)?;
                let Node::Scan {
                    access:
                        ScanAccess::Secondary {
                            key: IndexSearch::Outer { slot, .. },
                            ..
                        },
                    ..
                } = inner
                else {
                    return None;
                };
                let (name, field) = derived_probe::lookup(access, &self.right, inner)?;
                (outer, *slot, name, field, c)
            }
        };
        if !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            || condition.left_nulls.is_some()
        {
            return None;
        }
        let table = self.left.scan_path(access, outer, false, false)?;
        let parameter = format!(
            "{}.{}",
            quote(self.left.alias),
            ordered::input_name(access, outer, slot.0)?
        );
        let mut lines = vec![
            "Nested Loop Left Join".to_owned(),
            format!("  Filter: {}", conjunction(&self.filters)),
        ];
        child(&mut lines, vec![table]);
        child(
            &mut lines,
            vec![scan, format!("  Index Cond: ({key} = {parameter})")],
        );
        Some(lines)
    }
}
