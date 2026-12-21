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

//! Null extension with a skipped projection and a post-join restriction.
use super::*;
use query::Predicate;

pub(in crate::session::explain) struct Labels {
    prefix: Option<Range>,
    driver: Range,
    replaced: Range,
    qualification: String,
    filter: String,
    outputs: Option<(String, String)>,
}

impl Labels {
    pub(in super::super) fn capture(
        r: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        if !q.order.is_empty() || q.grouping.is_some() || q.limit.is_some() {
            return None;
        }
        let (prefix, source, filter) = match (q.sources.single_root()?, q.filter.as_slice()) {
            (
                s @ Source::Join {
                    kind: JoinKind::Left,
                    ..
                },
                [p],
            ) if q.relations.len() == 2 => (None, s, p),
            (
                Source::Join {
                    kind: JoinKind::Inner,
                    left,
                    right,
                    conditions,
                    ..
                },
                [],
            ) if !verbose && q.relations.len() == 3 => {
                let Source::Table(i) = q.sources.get(*left)? else {
                    return None;
                };
                let [p] = conditions.as_slice() else {
                    return None;
                };
                (
                    Some(Range::new(q.relations.get(i.0)?)?),
                    q.sources.get(*right)?,
                    p,
                )
            }
            _ => return None,
        };
        let Source::Join {
            kind: JoinKind::Left,
            left,
            right,
            conditions,
            ..
        } = source
        else {
            return None;
        };
        let (Source::Table(l), Source::Table(i)) = (q.sources.get(*left)?, q.sources.get(*right)?)
        else {
            return None;
        };
        let [on @ Predicate::Truth(e)] = conditions.as_slice() else {
            return None;
        };
        if !e.is_null_literal()
            && !matches!(e, Expr::Boolean(false))
            && !matches!(e,Expr::Call{function:query::Function::Cast,operands,..} if matches!(operands.as_ref(),[Expr::Null]))
        {
            return None;
        }
        let RangeTableEntry::Derived {
            query: sub,
            lateral: false,
            ..
        } = q.relations.get(i.0)?
        else {
            return None;
        };
        let [scan] = sub.relations.as_slice() else {
            return None;
        };
        if !sub.filter.is_empty()
            || sub.grouping.is_some()
            || sub.limit.is_some()
            || sub.options.distinct
            || sub.set.is_some()
        {
            return None;
        }
        let outputs = if verbose {
            let names = sub
                .projection
                .iter()
                .map(|t| r.plan_term(None, sub, &t.expression, true).ok())
                .collect::<Option<Vec<_>>>()?;
            let result = q
                .projection
                .iter()
                .map(|t| r.expanded_plan_term(q, &t.expression, true).ok())
                .collect::<Option<Vec<_>>>()?;
            Some((result.join(", "), names.join(", ")))
        } else {
            None
        };
        Some(Self {
            prefix,
            driver: Range::new(q.relations.get(l.0)?)?,
            replaced: Range::new(scan)?,
            qualification: r
                .plan_term(None, q, &Expr::Predicate(Box::new(on.clone())), true)
                .ok()?,
            filter: r
                .expanded_plan_term(q, &Expr::Predicate(Box::new(filter.clone())), true)
                .ok()?,
            outputs,
        })
    }
    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (outer, branch) = if let Some(prefix) = self.prefix {
            let (outer, child, c) = singleton::nested(node)?;
            if c.reuse != InnerReuse::Materialize
                || !c.predicates.is_empty()
                || !matches!(c.output, JoinOutput::Matches)
            {
                return None;
            }
            (Some(prefix.path(access, outer, false)?), child)
        } else {
            (None, node)
        };
        let Node::Filter { input, predicates } = branch else {
            return None;
        };
        let (left, right, c) = singleton::nested(input)?;
        if predicates.len() != 1
            || c.reuse != InnerReuse::Empty
            || !matches!(c.output, JoinOutput::PreserveLeft { .. })
            || c.left_nulls.is_some()
        {
            return None;
        }
        let mut lines = vec!["Nested Loop Left Join".into()];
        let mut driver = vec![self.driver.path(access, left, self.outputs.is_some())?];
        let mut result = vec!["Result".into()];
        let id = super::super::base(right)?;
        self.replaced.relation(access, id, false)?;
        if let Some((output, inner)) = self.outputs {
            lines.push(format!("  Output: {output}"));
            let columns =
                limited::scan_names(access, &self.driver, super::super::base(left)?, true)?;
            driver.push(format!("  Output: {}", columns.join(", ")));
            result.push(format!("  Output: {inner}"));
        }
        lines.push(format!("  Join Filter: {}", self.qualification));
        lines.push(format!("  Filter: {}", self.filter));
        result.push(format!(
            "  Replaces: Scan on {}",
            super::super::quote(self.replaced.alias)
        ));
        result.push("  One-Time Filter: false".into());
        child(&mut lines, driver);
        child(&mut lines, result);
        Some(if let Some(scan) = outer {
            scope::join(
                "Nested Loop",
                None,
                vec![scan],
                scope::wrap("Materialize", lines),
            )
        } else {
            lines
        })
    }
}
