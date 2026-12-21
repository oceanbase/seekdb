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

//! Ordered partial-index inputs of a merge join. The stream key
//! determines which equality is a merge clause and which are rechecked.
use super::*;
use executor::plan::{IndexSearch, ScanAccess};
use query::{Comparison, Predicate};
use sql_types::postgres::identifier::quote;

struct Equality {
    columns: [u64; 2],
    fields: [String; 2],
}

pub(in crate::session::explain) struct Labels {
    inputs: [Range; 2],
    equalities: Vec<Equality>,
    bounds: [Option<(u64, String)>; 2],
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [left, right] = q.relations.as_slice() else {
            return None;
        };
        let Source::Join {
            kind: JoinKind::Inner,
            conditions,
            ..
        } = q.sources.single_root()?
        else {
            return None;
        };
        if !q.order.is_empty()
            || !q.subqueries.is_empty()
            || q.grouping.is_some()
            || q.limit.is_some()
            || q.options.distinct
            || q.filter.len() < 2
            || conditions.is_empty()
        {
            return None;
        }
        let inputs = [Range::new(left)?, Range::new(right)?];
        let mut equalities = Vec::new();
        for p in conditions {
            let Predicate::Compare {
                left: l,
                right: h,
                operator,
                ..
            } = p
            else {
                return None;
            };
            let (Expr::Column(ColumnRef::Column(x)), Expr::Column(ColumnRef::Column(y))) = (l, h)
            else {
                return None;
            };
            if x.relation == y.relation
                || codegen::key_comparison(*operator) != Some(Comparison::Eq)
            {
                return None;
            }
            let mut columns = [x.catalog_id()?.0, y.catalog_id()?.0];
            let mut fields = [
                r.plan_term(None, q, l, true).ok()?,
                r.plan_term(None, q, h, true).ok()?,
            ];
            if x.relation.0 == 1 {
                columns.swap(0, 1);
                fields.swap(0, 1);
            }
            equalities.push(Equality { columns, fields });
        }
        let mut bounds = [None, None];
        let mut restrictions = [0, 0];
        for p in &q.filter {
            let mut side = None;
            let mut valid = true;
            p.clone().substitute_columns(&mut |v, level| {
                valid &= level == 0 && side.is_none_or(|i| v.relation.0 == i);
                side = Some(v.relation.0);
                None
            });
            let i = side.filter(|&i| valid && i < 2)?;
            if let Some((col, comparison, values)) = crate::rows::array_range(p) {
                let op = match comparison {
                    Comparison::Eq => "=",
                    Comparison::Le => "<=",
                    Comparison::Ge => ">=",
                    _ => return None,
                };
                let array = values
                    .iter()
                    .map(i64::to_string)
                    .collect::<Vec<_>>()
                    .join(",");
                bounds[i] = Some((col, format!("{op} ANY ('{{{array}}}'::integer[])")));
            } else {
                restrictions[i] += 1;
            }
        }
        if restrictions != [1, 1] {
            return None;
        }
        Some(Self {
            inputs,
            equalities,
            bounds,
        })
    }

    fn scan(
        &self,
        access: &Access<'_>,
        node: &Node,
        i: usize,
        slot: usize,
    ) -> Option<(u64, Vec<String>)> {
        let Node::Scan {
            table,
            access: ScanAccess::Secondary { index, key },
        } = node
        else {
            return None;
        };
        let binding = access.binding(table).ok()?;
        let (_, leaf) = binding.leaves().next()?;
        if !leaf
            .indexes()
            .iter()
            .any(|idx| idx.oid == *index && idx.partial)
        {
            return None;
        }
        let field = binding.table.codec().columns().get(slot)?;
        let bounded = match key {
            IndexSearch::Tuple(t) if !t.bitmap && t.heap.is_some() => !t.bound.is_empty(),
            IndexSearch::Point(_) | IndexSearch::SignedRange { .. } => true,
            _ => return None,
        };
        if bounded != self.bounds[i].is_some() {
            return None;
        }
        let mut lines = vec![self.inputs[i].scan_path(access, node, false, bounded)?];
        if let Some((column, bound)) = &self.bounds[i] {
            if *column != field.id {
                return None;
            }
            let name = quote(String::from_utf8(field.name.clone()).ok()?);
            lines.push(format!("  Index Cond: ({name} {bound})"));
        }
        Some((field.id, lines))
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Join {
            outer,
            inner: Inner::Query(inner),
            method: JoinMethod::Merge { keys },
            condition,
        } = node
        else {
            return None;
        };
        let [(l, r)] = keys.as_slice() else {
            return None;
        };
        if condition.output != JoinOutput::Matches
            || condition.left_nulls.is_some()
            || condition.lateral
            || condition.predicates.len() != self.equalities.len()
        {
            return None;
        }
        let (a, left) = self.scan(access, outer, 0, l.0)?;
        let (b, right) = self.scan(access, &inner.root, 1, r.0)?;
        let mut clause = None;
        let mut other = Vec::new();
        for Equality {
            columns,
            fields: [x, y],
        } in self.equalities
        {
            if columns == [a, b] && clause.is_none() {
                clause = Some(format!("  Merge Cond: ({x} = {y})"));
            } else {
                other.push(format!("({y} = {x})"));
            }
        }
        let mut lines = vec!["Merge Join".into(), clause?];
        if !other.is_empty() {
            lines.push(format!("  Join Filter: {}", conjunction(&other)));
        }
        child(&mut lines, left);
        child(&mut lines, right);
        Some(lines)
    }
}
