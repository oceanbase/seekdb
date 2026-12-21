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

//! Show the bound percentage and key filter at a parameterized sample.
use super::*;
use sql_types::postgres::identifier::quote;

pub(in crate::session::explain) struct Labels {
    outer: Range,
    sampled: Range,
    filter: String,
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [outer, RangeTableEntry::Derived {
            query: sub,
            lateral: true,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let [entry @ RangeTableEntry::Table(table)] = sub.relations.as_slice() else {
            return None;
        };
        if !matches!(
            table.sampling,
            Some(query::SampleClause::Table { seed: None, .. })
        ) || !q.filter.is_empty()
            || !sub.filter.is_empty()
            || !q.order.is_empty()
        {
            return None;
        }
        let Source::Join {
            kind: JoinKind::Inner,
            conditions,
            ..
        } = q.sources.single_root()?
        else {
            return None;
        };
        let [query::Predicate::Compare {
            left,
            right,
            operator,
            ..
        }] = conditions.as_slice()
        else {
            return None;
        };
        if codegen::key_comparison(*operator) != Some(query::Comparison::Eq) {
            return None;
        }
        let label = |e: &Expr| {
            let Expr::Column(ColumnRef::Column(v)) = e else {
                return None;
            };
            if v.relation.0 == 0 {
                return r.plan_term(None, q, e, true).ok();
            }
            let ColumnIdentity::Output(i) = v.identity else {
                return None;
            };
            r.plan_term(None, sub, &sub.projection.get(i.0)?.expression, false)
                .ok()
        };
        Some(Self {
            outer: Range::new(outer)?,
            sampled: Range::new(entry)?,
            filter: format!("({} = {})", label(left)?, label(right)?),
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (outer, inner, c) = singleton::nested(project(node))?;
        if !c.lateral || !c.predicates.is_empty() || !matches!(c.output, JoinOutput::Matches) {
            return None;
        }
        let Node::Filter { input, predicates } = project(inner) else {
            return None;
        };
        if predicates.len() != 1 {
            return None;
        }
        let Node::BindOuter { input } = &**input else {
            return None;
        };
        let Node::Sample {
            input,
            percent,
            block,
            seed: None,
            ..
        } = &**input
        else {
            return None;
        };
        let Node::Scan { table, .. } = &**input else {
            return None;
        };
        let field = |s: scalar::InputSlot| {
            Some(format!(
                "{}.{}",
                quote(self.outer.alias.clone()),
                ordered::input_name(access, outer, s.0)?
            ))
        };
        let mut slots = vec![];
        percent.visit_inputs(&mut |slot| slots.push(slot));
        let [rate] = slots.as_slice() else {
            return None;
        };
        let method = if *block { "system" } else { "bernoulli" };
        let mut right = vec![
            format!(
                "Sample Scan on {}",
                self.sampled.relation(access, table, false)?
            ),
            format!("  Sampling: {method} ({})", field(*rate)?),
            format!("  Filter: {}", self.filter),
        ];
        match c.reuse {
            InnerReuse::MemoizeBinary { first, second } => {
                let names = std::iter::once(first)
                    .chain(second)
                    .map(field)
                    .collect::<Option<Vec<_>>>()?;
                let mut lines = vec![
                    "Memoize".into(),
                    format!("  Cache Key: {}", names.join(", ")),
                    "  Cache Mode: binary".into(),
                ];
                super::child(&mut lines, right);
                right = lines;
            }
            InnerReuse::Scan => (),
            _ => return None,
        }
        Some(scope::join(
            "Nested Loop",
            None,
            vec![self.outer.path(access, outer, false)?],
            right,
        ))
    }
}
