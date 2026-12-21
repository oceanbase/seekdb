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

//! Track projected outer columns into the arms of a correlated Append.
//! Only a physical predicate on BindOuter supplies a one-time filter.
use super::*;
use sql_types::postgres::identifier::quote;

pub(in crate::session::explain) struct Labels {
    sides: [Range; 2],
    arms: Vec<(usize, String)>,
    output: Vec<String>,
}

fn sort(scan: String, fields: &[String], key: &str) -> Vec<String> {
    let output = format!("  Output: {}", fields.join(", "));
    let mut lines = vec![
        "Sort".to_owned(),
        output.clone(),
        format!("  Sort Key: {key}"),
    ];
    child(&mut lines, vec![scan, output]);
    lines
}

impl Labels {
    pub(in crate::session::explain::relational) fn capture(
        r: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
    ) -> Option<Self> {
        let [a, b, RangeTableEntry::Derived {
            query: set,
            lateral: true,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let set = set.set.as_ref()?;
        if set.operator != sql_types::query::SetOperator::UnionAll
            || !q.order.is_empty()
            || q.grouping.is_some()
        {
            return None;
        }
        let query::SetInput::Compound(branches) = &set.input else {
            return None;
        };
        let arms = branches
            .iter()
            .map(|b| {
                let [p] = b.query.projection.as_slice() else {
                    return None;
                };
                let Expr::OuterColumn {
                    levels: 1,
                    value: ColumnRef::Column(v),
                } = &p.expression
                else {
                    return None;
                };
                if v.relation.0 >= 2 {
                    return None;
                }
                Some((
                    v.relation.0,
                    r.plan_term(Some(q), &b.query, &p.expression, true).ok()?,
                ))
            })
            .collect::<Option<Vec<_>>>()?;
        let mut output = vec![];
        for p in &q.projection {
            let Expr::Column(ColumnRef::Column(v)) = &p.expression else {
                return None;
            };
            output.push(if v.relation.0 == 2 {
                format!("({})", arms.first()?.1)
            } else {
                r.plan_term(None, q, &p.expression, true).ok()?
            });
        }
        Some(Self {
            sides: [Range::new(a)?, Range::new(b)?],
            arms,
            output,
        })
    }

    pub(in crate::session::explain::relational) fn render(
        self,
        access: &Access<'_>,
        root: &Node,
    ) -> Option<Vec<String>> {
        let (prefix, Node::Append { children }, c) = nested(project(root))? else {
            return None;
        };
        if !c.lateral
            || !matches!(c.output, JoinOutput::Matches)
            || c.left_nulls.is_some()
            || !c.predicates.iter().all(|p| always_true(p))
            || !c.on_probes.is_empty()
            || children.len() != self.arms.len()
        {
            return None;
        }
        let Node::Join {
            outer,
            inner: Inner::Table(t),
            method: JoinMethod::Merge { keys },
            condition,
        } = prefix
        else {
            return None;
        };
        if !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            || condition.left_nulls.is_some()
            || condition.predicates.len() != 1
            || !condition.on_probes.is_empty()
        {
            return None;
        }
        let [(l, r)] = keys.as_slice() else {
            return None;
        };
        let [a, b] = self.sides;
        let binding = access.binding(t).ok()?;
        let rhs = &binding.table.codec().columns().get(r.0)?.name;
        let left = format!(
            "{}.{}",
            quote(a.alias.clone()),
            ordered::input_name(access, outer, l.0)?
        );
        let right = format!(
            "{}.{}",
            quote(b.alias.clone()),
            quote(String::from_utf8(rhs.clone()).ok()?)
        );
        let mut append = vec!["Append".into()];
        let mut fields = [Vec::new(), Vec::new()];
        for ((side, label), arm) in self.arms.iter().zip(children) {
            let (mut input, [Item::Forward(slot)]) = items(arm)? else {
                return None;
            };
            let mut lines = vec!["Result".into(), format!("  Output: {label}")];
            if let Node::Filter {
                input: scan,
                predicates,
            } = input
            {
                let [p] = predicates.as_slice() else {
                    return None;
                };
                let Kind::IsNotNull(expr) = p.kind() else {
                    return None;
                };
                if expr.input_slot()? != *slot {
                    return None;
                }
                lines.push(format!("  One-Time Filter: ({label} IS NOT NULL)"));
                input = scan;
            }
            if !matches!(input,Node::BindOuter{input} if matches!(**input,Node::OneRow)) {
                return None;
            }
            child(&mut append, lines);
            if !fields[*side].contains(label) {
                fields[*side].push(label.clone());
            }
        }
        let output = fields
            .iter()
            .flatten()
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        for (cols, key) in fields.iter_mut().zip([&left, &right]) {
            if !cols.contains(key) {
                cols.push(key.clone());
            }
        }
        let mut join = vec![
            "Merge Left Join".into(),
            format!("  Output: {output}"),
            format!("  Merge Cond: ({left} = {right})"),
        ];
        child(
            &mut join,
            sort(a.scan(access, base(outer)?, true)?, &fields[0], &left),
        );
        child(
            &mut join,
            sort(b.scan(access, t, true)?, &fields[1], &right),
        );
        let mut top = vec![
            "Nested Loop".into(),
            format!("  Output: {}", self.output.join(", ")),
        ];
        child(&mut top, join);
        child(&mut top, append);
        Some(top)
    }
}
