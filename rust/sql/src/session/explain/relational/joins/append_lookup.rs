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

//! Deparse the bound append key and its consumers with the actual
//! scan aliases. Each literal arm retains its own startup qualification.
use super::*;
use executor::plan::{IndexSearch, ScanAccess};
use scalar::InputSlot;

pub(in crate::session::explain) struct Labels {
    table: Range,
    key: String,
    bound: String,
    value: String,
    constants: Vec<String>,
}
fn output(text: &str) -> String {
    format!("  Output: {text}")
}
fn limit(value: &str, source: &str) -> Vec<String> {
    let mut lines = vec!["Limit".into(), output(value)];
    child(&mut lines, vec!["Result".into(), output(source)]);
    lines
}
fn bounded(node: &Node) -> Option<&Node> {
    let Node::Limit {
        input,
        count: 1,
        offset: 0,
    } = node
    else {
        return None;
    };
    Some(input)
}
impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [RangeTableEntry::Derived { query: parent, .. }, RangeTableEntry::Derived {
            query: consumer,
            lateral: true,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        if !q.filter.is_empty()
            || q.grouping.is_some()
            || !q.order.is_empty()
            || !consumer.relations.is_empty()
        {
            return None;
        }
        let [target] = parent.projection.as_slice() else {
            return None;
        };
        let Expr::Column(ColumnRef::Column(v)) = &target.expression else {
            return None;
        };
        let ColumnIdentity::Output(selected) = v.identity else {
            return None;
        };
        let RangeTableEntry::Derived { query: pair, .. } = parent.relations.get(v.relation.0)?
        else {
            return None;
        };
        let [RangeTableEntry::Derived { query: set, .. }, RangeTableEntry::Derived { query: driver, .. }] =
            pair.relations.as_slice()
        else {
            return None;
        };
        let [param] = driver.projection.as_slice() else {
            return None;
        };
        if !driver.relations.is_empty() || driver.limit.is_none() || consumer.limit.is_none() {
            return None;
        }
        let bound = r.result_term(driver, &param.expression).ok()?;
        let set = set.set.as_ref()?;
        if set.operator != sql_types::query::SetOperator::UnionAll {
            return None;
        }
        let query::SetInput::Compound(members) = &set.input else {
            return None;
        };
        let (first, rest) = members.split_first()?;
        let [table] = first.query.relations.as_slice() else {
            return None;
        };
        let [field] = first.query.projection.as_slice() else {
            return None;
        };
        let key = r
            .plan_term(None, &first.query, &field.expression, true)
            .ok()?;
        let constants = rest
            .iter()
            .map(|arm| {
                let [item] = arm.query.projection.as_slice() else {
                    return None;
                };
                if !arm.query.relations.is_empty() {
                    return None;
                }
                r.result_term(&arm.query, &item.expression).ok()
            })
            .collect::<Option<Vec<_>>>()?;
        let labels = [vec![key.clone()], vec![format!("({bound})")]];
        let value = r
            .input_plan_term(pair, &labels, &pair.projection.get(selected.0)?.expression)
            .ok()?;
        Some(Self {
            table: Range::new(table)?,
            key,
            bound,
            value,
            constants,
        })
    }
    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (driver, right, c) = singleton::nested(node)?;
        let (Node::OneRow, [ProjectionItem::Constant(_)]) = singleton::items(bounded(driver)?)?
        else {
            return None;
        };
        let (project, consumer, bind) = singleton::nested(right)?;
        if !c.lateral
            || !bind.lateral
            || c.output != JoinOutput::Matches
            || bind.output != JoinOutput::Matches
            || c.reuse != InnerReuse::Scan
            || bind.reuse != InnerReuse::Scan
        {
            return None;
        }
        let (Node::BindOuter { input }, _) = singleton::items(project)? else {
            return None;
        };
        let Node::Append { children } = &**input else {
            return None;
        };
        let (first, rest) = children.split_first()?;
        let scan = match first {
            Node::Projection { input, expressions: executor::plan::Projection::Prefix(1) } => input.as_ref(),
            _ => {
                let (scan, [ProjectionItem::Forward(_)]) = singleton::items(first)? else { return None };
                scan
            }
        };
        if rest.len() != self.constants.len()
            || !matches!(
                scan,
                Node::Scan {
                    access: ScanAccess::Secondary {
                        key: IndexSearch::Outer {
                            slot: InputSlot(0),
                            position: 0,
                            covered: true
                        },
                        ..
                    },
                    ..
                }
            )
        {
            return None;
        }
        let (Node::BindOuter { input }, [ProjectionItem::Forward(_)]) =
            singleton::items(bounded(consumer)?)?
        else {
            return None;
        };
        if !matches!(**input, Node::OneRow) {
            return None;
        }
        let mut append = vec!["Append".into()];
        child(
            &mut append,
            vec![
                self.table.path(access, scan, true)?,
                output(&self.key),
                format!("  Index Cond: ({} = ({}))", self.key, self.bound),
            ],
        );
        for (branch, value) in rest.iter().zip(self.constants) {
            let (Node::Filter { input, predicates }, [ProjectionItem::Forward(_)]) =
                singleton::items(branch)?
            else {
                return None;
            };
            let Node::BindOuter { input } = &**input else {
                return None;
            };
            let (Node::OneRow, [ProjectionItem::Constant(_)]) = singleton::items(input)? else {
                return None;
            };
            if predicates.len() != 1 {
                return None;
            }
            child(
                &mut append,
                vec![
                    "Result".into(),
                    output(&value),
                    format!("  One-Time Filter: (({}) = {value})", self.bound),
                ],
            );
        }
        let mut result = vec![
            "Result".into(),
            output(&format!("{}, {}", self.key, self.value)),
        ];
        child(&mut result, append);
        let projected = format!("({})", self.value);
        let forwarded = format!("({projected})");
        let inner = scope::join(
            "Nested Loop",
            Some(output(&format!("{}, {forwarded}", self.key))),
            result,
            limit(&forwarded, &projected),
        );
        Some(scope::join(
            "Nested Loop",
            Some(output(&format!("{}, {forwarded}", self.value))),
            limit(&self.bound, &self.bound),
            inner,
        ))
    }
}
