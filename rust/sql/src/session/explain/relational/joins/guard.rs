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

//! Render a correlated scan controlled by a nullable join output.
//! The outer reference must retain its projection boundary even when
//! the source expression was a constant.
use super::*;
use executor::plan::ProbeKind;
use query::{Predicate, SubqueryKind};

pub(in crate::session::explain) struct Guard {
    join: Tree,
    scan: Range,
    targets: Vec<String>,
    filter: String,
    value: String,
    negated: bool,
}

impl Guard {
    pub(in super::super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
    ) -> Option<Self> {
        let [child] = q.subqueries.as_slice() else {
            return None;
        };
        let [entry] = child.relations.as_slice() else {
            return None;
        };
        let [Predicate::NullTest {
            operand: Expr::OuterColumn { levels: 1, value },
            negated,
        }] = child.filter.as_slice()
        else {
            return None;
        };
        let [Predicate::Compare {
            operator,
            left,
            right,
            ..
        }] = q.filter.as_slice()
        else {
            return None;
        };
        if codegen::key_comparison(*operator) != Some(query::Comparison::Eq)
            || q.grouping.is_some()
            || !q.having.is_empty()
        {
            return None;
        }
        let operand = |e: &Expr| match e {
            Expr::Subquery {
                index: 0,
                kind: SubqueryKind::Scalar,
                ..
            } => Some("(SubPlan expr_1)".to_owned()),
            _ => resolver.expanded_plan_term(q, e, true).ok(),
        };
        let filter = format!("({} = {})", operand(left)?, operand(right)?);
        let targets = q
            .projection
            .iter()
            .map(|p| resolver.expanded_plan_term(q, &p.expression, true).ok())
            .collect::<Option<_>>()?;
        let mut join = Tree::capture(resolver, q, q.sources.root_id()?)?;
        let Source::Join { conditions, .. } = q.sources.single_root()? else {
            return None;
        };
        let [Predicate::Compare {
            left: a @ Expr::Column(ColumnRef::Column(x)),
            right: b @ Expr::Column(ColumnRef::Column(y)),
            operator,
            ..
        }] = conditions.as_slice()
        else {
            return None;
        };
        if codegen::key_comparison(*operator) != Some(query::Comparison::Eq) {
            return None;
        }
        let (a, b) = if x.relation.0 < y.relation.0 {
            (a, b)
        } else {
            (b, a)
        };
        let Tree::Join { equality, .. } = &mut join else {
            return None;
        };
        *equality = Some(vec![[
            resolver.expanded_plan_term(q, a, true).ok()?,
            resolver.expanded_plan_term(q, b, true).ok()?,
        ]]);
        Some(Self {
            join,
            scan: Range::new(entry)?,
            targets,
            filter,
            value: resolver
                .expanded_plan_term(q, &Expr::Column(value.clone()), true)
                .ok()?,
            negated: *negated,
        })
    }
    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let mut lines = vec![];
        let node = if let Node::Sort { keys, input, .. } = node {
            lines.push("Sort".into());
            lines.push(format!(
                "  Sort Key: {}",
                ordered::Labels::keys(&self.targets, keys)?
            ));
            project(input)
        } else {
            node
        };
        let Node::Filter { input, predicates } = node else {
            return None;
        };
        if predicates.len() != 1 {
            return None;
        }
        let Node::ScalarApply { outer, probes } = input.as_ref() else {
            return None;
        };
        let [probe] = probes.as_slice() else {
            return None;
        };
        if probe.independent || !matches!(probe.kind, ProbeKind::Scalar) {
            return None;
        }
        let Node::Join {
            method: JoinMethod::Hash { .. },
            ..
        } = outer.as_ref()
        else {
            return None;
        };
        let mut rows = self.join.render(access, outer, &mut vec![])?;
        let index = rows.iter().position(|s| s.starts_with("  ->"))?;
        rows.insert(index, format!("  Filter: {}", self.filter));
        let mut n = &probe.input;
        let mut sub = vec![];
        let mut pad = "    ".to_owned();
        if let Node::Limit {
            input, offset: 0, ..
        } = n
        {
            sub.push(format!("{pad}->  Limit"));
            pad.push_str("      ");
            n = input;
        }
        n = project(n);
        let (_, negated) = n.outer_null_test()?;
        if negated != self.negated {
            return None;
        }
        let Node::Filter { input, .. } = n else {
            return None;
        };
        let Node::BindOuter { input } = input.as_ref() else {
            return None;
        };
        let sql = if negated { "IS NOT NULL" } else { "IS NULL" };
        rows.push("  SubPlan expr_1".into());
        rows.extend(sub);
        rows.push(format!("{pad}->  Result"));
        rows.push(format!(
            "{pad}      One-Time Filter: ({} {sql})",
            self.value
        ));
        rows.push(format!(
            "{pad}      ->  {}",
            self.scan.scan(access, super::super::base(input)?, false)?
        ));
        if lines.is_empty() {
            return Some(rows);
        }
        child(&mut lines, rows);
        Some(lines)
    }
}
