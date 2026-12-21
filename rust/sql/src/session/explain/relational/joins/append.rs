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

//! Describe an Append projection at each null-extension boundary. The
//! parent's expression names the first arm, while every arm retains its
//! own target list and the nullable value remains a physical slot.
pub(in crate::session::explain::relational) mod forward;
mod hash;
pub(in crate::session::explain::relational) mod shared;
pub(in crate::session::explain::relational) mod correlated;
use super::super::base;
use super::parameterized::{always_true, scan};
use super::singleton::{items, nested};
use super::*;
use executor::plan::{JoinCondition, ProjectionItem as Item};
use scalar::PhysicalExprKind as Kind;

type Condition = JoinCondition<crate::rows::BindingId, sql_types::Oid>;

pub(in crate::session::explain) struct Labels {
    outer: Range,
    terms: Vec<String>,
    output: Vec<String>,
    probes: Option<(Range, Vec<Range>)>,
}

fn unqualified_left(c: &Condition) -> bool {
    matches!(c.output, JoinOutput::PreserveLeft { .. })
        && c.predicates.iter().all(|p| always_true(p))
        && c.left_nulls.is_none()
        && c.on_probes.is_empty()
}
fn null_slot(predicates: &[std::sync::Arc<scalar::PhysicalExpr>]) -> Option<usize> {
    let [p] = predicates else { return None };
    let Kind::IsNull(v) = p.kind() else {
        return None;
    };
    Some(v.input_slot()?.0)
}

fn buffered(output: &str, rows: Vec<String>) -> Vec<String> {
    let mut lines = vec!["Materialize".to_owned()];
    if !output.is_empty() {
        lines.push(format!("  Output: {output}"));
    }
    child(&mut lines, rows);
    lines
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, RangeTableEntry::Derived {
            query: set,
            lateral: false,
            ..
        }, rest @ ..] = q.relations.as_slice()
        else {
            return None;
        };
        let set = set.set.as_ref()?;
        if set.operator != sql_types::query::SetOperator::UnionAll
            || q.grouping.is_some()
            || !q.order.is_empty()
        {
            return None;
        }
        let query::SetInput::Compound(branches) = &set.input else {
            return None;
        };
        let terms = branches
            .iter()
            .map(|b| {
                let [t] = b.query.projection.as_slice() else {
                    return None;
                };
                if !b.query.relations.is_empty() || !b.query.filter.is_empty() {
                    return None;
                }
                r.result_term(&b.query, &t.expression).ok()
            })
            .collect::<Option<Vec<_>>>()?;
        let first = terms.first()?;
        let probes = match rest {
            [] if matches!(q.filter.as_slice(), [query::Predicate::NullTest {
                operand: Expr::Column(ColumnRef::Column(v)), negated: false,
            }] if v.relation.0 == 1 && matches!(v.identity, ColumnIdentity::Output(i) if i.0 == 0)) =>
            {
                None
            }
            [RangeTableEntry::Derived {
                query,
                lateral: true,
                ..
            }, rest @ ..]
                if !rest.is_empty() && q.filter.is_empty() =>
            {
                let [b] = query.relations.as_slice() else {
                    return None;
                };
                Some((
                    Range::new(b)?,
                    rest.iter().map(Range::new).collect::<Option<_>>()?,
                ))
            }
            _ => return None,
        };
        let output = q
            .projection
            .iter()
            .map(|p| match &p.expression {
                Expr::Column(ColumnRef::Column(v)) if probes.is_none() && v.relation.0 == 0 => {
                    r.plan_term(None, q, &p.expression, true).ok()
                }
                Expr::Column(ColumnRef::Column(v))
                    if probes.is_none()
                        && v.relation.0 == 1
                        && matches!(v.identity,ColumnIdentity::Output(i) if i.0==0) =>
                {
                    Some(format!("({first})"))
                }
                Expr::SignedInteger { value, .. } => Some(value.to_string()),
                _ => None,
            })
            .collect::<Option<_>>()?;
        Some(Self {
            outer: Range::new(a)?,
            terms,
            output,
            probes,
        })
    }

    fn append(
        &self,
        access: &Access<'_>,
        node: &Node,
        output: &str,
        filter: bool,
        join_filter: Option<String>,
    ) -> Option<Vec<String>> {
        let (left, Node::Append { children }, cond) = nested(node)? else {
            return None;
        };
        if !matches!(cond.output, JoinOutput::PreserveLeft { .. })
            || cond.left_nulls.is_some()
            || !cond.on_probes.is_empty()
            || (join_filter.is_none() && !unqualified_left(cond))
            || cond.reuse != InnerReuse::Materialize
            || cond.lateral
            || children.len() != self.terms.len()
        {
            return None;
        }
        let key = format!("({})", self.terms.first()?);
        let mut lines = vec![
            "Nested Loop Left Join".into(),
            format!("  Output: {output}"),
        ];
        if let Some(qual) = join_filter {
            lines.push(format!("  Join Filter: {qual}"));
        }
        if filter {
            lines.push(format!("  Filter: ({key} IS NULL)"));
        }
        child(&mut lines, scan(&self.outer, access, left)?);
        let mut append = vec!["Append".to_owned()];
        for (arm, label) in children.iter().zip(&self.terms) {
            let (Node::OneRow, [_]) = items(arm)? else {
                return None;
            };
            child(
                &mut append,
                vec!["Result".into(), format!("  Output: {label}")],
            );
        }
        child(&mut lines, buffered(&key, append));
        Some(lines)
    }

    pub(in super::super) fn render(self, access: &Access<'_>, root: &Node) -> Option<Vec<String>> {
        let node = project(root);
        let output = self.output.join(", ");
        let Some((b, ranges)) = &self.probes else {
            let Node::Filter { input, predicates } = node else {
                return None;
            };
            null_slot(predicates)?;
            return self.append(access, input, &output, true, None);
        };
        if matches!(
            node,
            Node::Join {
                method: JoinMethod::HashPairs { .. },
                ..
            }
        ) {
            return self.hash_chain(access, node, b, ranges, &output);
        }
        let [c] = ranges.as_slice() else { return None };
        let Node::Join {
            outer,
            inner: Inner::Table(t),
            method: JoinMethod::NestedLoop { probe: None },
            condition,
        } = node
        else {
            return None;
        };
        if condition.reuse != InnerReuse::Materialize
            || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            || condition.left_nulls.is_some()
            || condition.lateral
            || !condition.on_probes.is_empty()
        {
            return None;
        }
        let (input, probe, cond) = nested(outer)?;
        if !cond.lateral || !unqualified_left(cond) {
            return None;
        }
        let InnerReuse::Memoize { slot, .. } = cond.reuse else {
            return None;
        };
        let (Node::BindOuter { input: source }, [Item::Forward(f)]) = items(probe)? else {
            return None;
        };
        let key = format!("({})", self.terms.first()?);
        let first = self.append(access, input, &key, false, None)?;
        // Forwarded slots include system attributes and can be wider than
        // the stored row. The probe adds one result after its input key.
        let pos = slot.0;
        if f.0 != pos || null_slot(&condition.predicates)? != pos + 1 {
            return None;
        }
        let value = format!("({key})");
        let mut memo = vec![
            "Memoize".into(),
            format!("  Output: {value}"),
            format!("  Cache Key: {key}"),
            "  Cache Mode: binary".into(),
        ];
        child(
            &mut memo,
            vec![
                b.scan(access, base(source)?, true)?,
                format!("  Output: {key}"),
            ],
        );
        let mut middle = vec!["Nested Loop Left Join".into(), format!("  Output: {value}")];
        child(&mut middle, first);
        child(&mut middle, memo);
        let mut top = vec![
            "Nested Loop Left Join".into(),
            format!("  Output: {output}"),
            format!("  Join Filter: ({value} IS NULL)"),
        ];
        child(&mut top, middle);
        child(&mut top, buffered("", vec![c.scan(access, t, true)?]));
        Some(top)
    }
}
