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

//! Explain partitionwise hash joins using the selected scan handles.
use super::super::quote;
use super::*;
use scalar::PhysicalExprKind as Kind;

pub(in crate::session::explain) struct Labels {
    ranges: [Range; 2],
    targets: Vec<String>,
}

fn restriction(access: &Access<'_>, scan: &Node, expr: &scalar::PhysicalExpr) -> Option<String> {
    let Kind::Call {
        function,
        arguments,
        ..
    } = expr.kind()
    else {
        return None;
    };
    let [a, b] = arguments.as_ref() else {
        return None;
    };
    let term = |arg: &scalar::PhysicalExpr| match arg.kind() {
        Kind::Constant(v) => Some(v.as_i64().ok()??.to_string()),
        _ => ordered::input_name(access, scan, arg.input_slot()?.0),
    };
    Some(format!(
        "({} {} {})",
        term(a)?,
        function.comparison()?.symbol(),
        term(b)?
    ))
}

fn leaf(
    access: &Access<'_>,
    range: &Range,
    number: usize,
    node: &Node,
    slot: usize,
) -> Option<(Vec<String>, String)> {
    let alias = if number == 0 {
        range.alias.clone()
    } else {
        format!("{}_{number}", range.alias)
    };
    let range = Range {
        schema: range.schema.clone(),
        alias: alias.clone(),
    };
    let (scan, filters) = match node {
        Node::Filter { input, predicates } => (input.as_ref(), predicates.as_slice()),
        _ => (node, &[][..]),
    };
    let Node::Scan { table, .. } = scan else {
        return None;
    };
    if !access.binding(table).ok()?.table.is_partitioned() {
        return None;
    }
    let mut lines = vec![range.path(access, scan, false)?];
    if !filters.is_empty() {
        let labels = filters
            .iter()
            .map(|p| restriction(access, scan, p))
            .collect::<Option<Vec<_>>>()?;
        lines.push(format!("  Filter: {}", conjunction(&labels)));
    }
    let key = format!(
        "{}.{}",
        quote(alias),
        ordered::input_name(access, scan, slot)?
    );
    Some((lines, key))
}

impl Labels {
    pub(in crate::session::explain) fn capture(
        r: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
    ) -> Option<Self> {
        let [a, b] = q.relations.as_slice() else {
            return None;
        };
        let ranges = [Range::new(a)?, Range::new(b)?];
        let targets = q
            .projection
            .iter()
            .map(|t| r.plan_term(None, q, &t.expression, true).ok())
            .collect::<Option<_>>()?;
        Some(Self { ranges, targets })
    }
    pub(in crate::session::explain) fn render(
        self,
        access: &Access<'_>,
        root: &Node,
    ) -> Option<Vec<String>> {
        let (node, sort) = match root {
            Node::Sort {
                input,
                keys,
                presorted: 0,
                ..
            } => (
                input.as_ref(),
                Some(ordered::Labels::keys(&self.targets, keys)?),
            ),
            _ => (root, None),
        };
        let (children, first) = match project(node) {
            Node::Append { children } => (children.as_slice(), 1),
            join @ Node::Join { .. } => (std::slice::from_ref(join), 0),
            _ => return None,
        };
        let mut append = vec!["Append".to_string()];
        for (i, join) in children.iter().enumerate() {
            let Node::Join {
                outer,
                inner: Inner::Query(inner),
                method:
                    JoinMethod::HashPairs {
                        keys, build_left, ..
                    },
                condition,
            } = join
            else {
                return None;
            };
            if !condition.predicates.is_empty()
                || condition.lateral
                || !condition.on_probes.is_empty()
            {
                return None;
            }
            let [(l, r)] = keys.as_slice() else {
                return None;
            };
            let left = leaf(access, &self.ranges[0], i + first, outer, l.0)?;
            let right = leaf(access, &self.ranges[1], i + first, &inner.root, r.0)?;
            let ((probe, a), (build, b)) = if *build_left {
                (right, left)
            } else {
                (left, right)
            };
            let name = match (condition.output, condition.left_nulls, *build_left) {
                (JoinOutput::Matches, None, _) => "Hash Join",
                (JoinOutput::PreserveLeft { .. }, Some(_), _) => "Hash Full Join",
                (JoinOutput::PreserveLeft { .. }, None, false)
                | (JoinOutput::Matches, Some(_), true) => "Hash Left Join",
                (JoinOutput::PreserveLeft { .. }, None, true)
                | (JoinOutput::Matches, Some(_), false) => "Hash Right Join",
                _ => return None,
            };
            let mut hash = vec!["Hash".into()];
            child(&mut hash, build);
            let mut lines = vec![name.into(), format!("  Hash Cond: ({a} = {b})")];
            child(&mut lines, probe);
            child(&mut lines, hash);
            if first == 0 {
                append = lines;
            } else {
                child(&mut append, lines);
            }
        }
        if let Some(keys) = sort {
            let mut lines = vec!["Sort".into(), format!("  Sort Key: {keys}")];
            child(&mut lines, append);
            Some(lines)
        } else {
            Some(append)
        }
    }
}
