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

//! A parent hash join with partition-local joins on its build side.
use super::*;

pub(super) struct Terms {
    on: String,
    filters: Vec<String>,
}

impl Terms {
    pub(super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [_, RangeTableEntry::Derived {
            query,
            lateral: true,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        if query.relations.len() != 2 {
            return None;
        }
        let Source::Join {
            kind: JoinKind::Left,
            conditions,
            ..
        } = q.sources.single_root()?
        else {
            return None;
        };
        let [on] = conditions.as_slice() else {
            return None;
        };
        let label = |p: &query::Predicate| {
            r.expanded_plan_term(q, &Expr::Predicate(Box::new(p.clone())), true)
                .ok()
        };
        Some(Self {
            on: label(on)?,
            filters: q.filter.iter().map(label).collect::<Option<_>>()?,
        })
    }

    pub(super) fn render(
        &self,
        access: &Access<'_>,
        ranges: &[Range],
        node: &Node,
    ) -> Option<Vec<String>> {
        let [driver, a, b] = ranges else { return None };
        let (node, filters) = match node {
            Node::Filter { input, predicates } => (input.as_ref(), predicates.len()),
            n => (n, 0),
        };
        let Node::Join {
            outer,
            inner: Inner::Query(inner),
            method:
                JoinMethod::HashPairs {
                    keys,
                    build_left: false,
                    ..
                },
            condition,
        } = node
        else {
            return None;
        };
        if filters != self.filters.len()
            || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            || condition.left_nulls.is_some()
            || condition.predicates.len() != 1
            || condition.lateral
            || keys.len() != 1
            || !matches!(outer.as_ref(), Node::Append { .. })
        {
            return None;
        }
        let (scan, _) = leaf(access, driver, 0, outer, keys[0].0 .0)?;
        let Node::Append { children } = project(&inner.root) else {
            return None;
        };
        let mut append = vec!["Append".into()];
        for (i, branch) in children.iter().enumerate() {
            let Node::Join {
                outer,
                inner: Inner::Table(table),
                method:
                    JoinMethod::HashPairs {
                        keys, build_left, ..
                    },
                condition,
            } = branch
            else {
                return None;
            };
            if condition.output != JoinOutput::Matches
                || condition.left_nulls.is_some()
                || condition.predicates.len() != 1
            {
                return None;
            }
            let [(l, r)] = keys.as_slice() else {
                return None;
            };
            let left = leaf(access, a, i + 1, outer, l.0)?;
            let range = Range {
                schema: b.schema.clone(),
                alias: format!("{}_{}", b.alias, i + 1),
            };
            let binding = access.binding(table).ok()?;
            let name = quote(
                String::from_utf8(binding.table.codec().columns().get(r.0)?.name.clone()).ok()?,
            );
            let right = (
                vec![range.scan(access, table, false)?],
                format!("{}.{name}", quote(range.alias)),
            );
            let ((probe, x), (build, y)) = if *build_left {
                (right, left)
            } else {
                (left, right)
            };
            let mut lines = vec!["Hash Join".into(), format!("  Hash Cond: ({x} = {y})")];
            child(&mut lines, probe);
            child(&mut lines, scope::wrap("Hash", build));
            child(&mut append, lines);
        }
        let mut lines = vec!["Hash Left Join".into(), format!("  Hash Cond: {}", self.on)];
        if !self.filters.is_empty() {
            lines.push(format!("  Filter: {}", conjunction(&self.filters)))
        }
        child(&mut lines, scan);
        child(&mut lines, scope::wrap("Hash", append));
        Some(lines)
    }
}
