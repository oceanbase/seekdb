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

//! A projected hash join can be followed by joins which change only
//! multiplicity. Walk these physical inputs from the outside in.
use super::super::quote;
use super::*;

pub(in super::super) struct Labels {
    ranges: Vec<Range>,
    output: String,
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        if q.relations.len() < 3
            || !q.filter.is_empty()
            || q.grouping.is_some()
            || !q.order.is_empty()
        {
            return None;
        }
        let output = q
            .projection
            .iter()
            .map(|p| {
                if !matches!(&p.expression,Expr::Column(ColumnRef::Column(v)) if v.relation.0==1) {
                    return None;
                }
                r.plan_term(None, q, &p.expression, true).ok()
            })
            .collect::<Option<Vec<_>>>()?;
        let ranges = q
            .relations
            .iter()
            .map(Range::new)
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            ranges,
            output: format!("  Output: {}", output.join(", ")),
        })
    }

    pub(in super::super) fn render(
        mut self,
        access: &Access<'_>,
        mut node: &Node,
    ) -> Option<Vec<String>> {
        let mut tails = Vec::new();
        while self.ranges.len() > 2 {
            let Node::Join {
                outer,
                inner: Inner::Table(table),
                condition,
                method: JoinMethod::NestedLoop { probe: None },
            } = node
            else {
                return None;
            };
            if !matches!(condition.output, JoinOutput::PreserveLeft { .. })
                || condition.left_nulls.is_some()
                || !condition
                    .predicates
                    .iter()
                    .all(|p| parameterized::always_true(p))
            {
                return None;
            }
            let mut lines = vec![self.ranges.pop()?.scan(access, table, true)?];
            match condition.reuse {
                InnerReuse::Materialize => {
                    let mut cached = vec!["Materialize".to_owned()];
                    child(&mut cached, lines);
                    lines = cached;
                }
                InnerReuse::Scan => (),
                _ => return None,
            }
            tails.push(lines);
            node = outer;
        }
        let [a, b] = self.ranges.as_slice() else {
            return None;
        };
        let Node::Join {
            outer,
            inner: Inner::Table(table),
            condition,
            method:
                JoinMethod::Hash {
                    outer: keys,
                    inner: key,
                },
        } = node
        else {
            return None;
        };
        if !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            || condition.left_nulls.is_some()
            || condition.predicates.len() > 1
        {
            return None;
        }
        let [lhs] = keys.as_slice() else { return None };
        let left = format!(
            "{}.{}",
            quote(a.alias.clone()),
            ordered::input_name(access, outer, lhs.0)?
        );
        let binding = access.binding(table).ok()?;
        let column = binding.table.codec().columns().get(key.0)?;
        let right = format!(
            "{}.{}",
            quote(b.alias.clone()),
            quote(String::from_utf8(column.name.clone()).ok()?)
        );
        let mut lines = vec![
            "Hash Left Join".into(),
            self.output.clone(),
            format!("  Hash Cond: ({left} = {right})"),
        ];
        child(
            &mut lines,
            vec![
                a.scan_path(access, outer, true, false)?,
                format!("  Output: {left}"),
            ],
        );
        let mut hash = vec!["Hash".into(), self.output.clone()];
        child(
            &mut hash,
            vec![b.scan(access, table, true)?, self.output.clone()],
        );
        child(&mut lines, hash);
        for tail in tails.into_iter().rev() {
            let mut parent = vec!["Nested Loop Left Join".into(), self.output.clone()];
            child(&mut parent, lines);
            child(&mut parent, tail);
            lines = parent;
        }
        Some(lines)
    }
}
