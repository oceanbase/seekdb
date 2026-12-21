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

//! Show the parameterized VALUES filter above the array hash join.
use super::super::quote;
use super::*;
use scalar::{PhysicalExpr, PhysicalExprKind as Kind};

pub(in super::super) struct Labels {
    function: String,
    field: String,
}

fn column(e: &PhysicalExpr) -> Option<String> {
    match e.kind() {
        Kind::Input(slot) => Some(format!(r#""*VALUES*_1".column{}"#, slot.0 + 1)),
        Kind::OuterInput(slot) => Some(format!(r#""*VALUES*".column{}"#, slot.0 + 1)),
        _ => None,
    }
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        if q.grouping.is_some() || !matches!(q.sources.single_root(),
            Some(Source::Join { kind: JoinKind::Left, .. }))
        {
            return None;
        }
        let [_, _, RangeTableEntry::Generator {
            argument:
                Expr::Call {
                    function: query::Function::Procedure(p),
                    ..
                },
            columns,
            alias,
            ordinality: false,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let [col] = columns.as_slice() else {
            return None;
        };
        let name = r.function_label(p.oid).ok()?;
        let alias = quote(String::from_utf8(alias.to_vec()).ok()?);
        let field = format!("{}.{}", alias, quote(String::from_utf8(col.clone()).ok()?));
        let function = if name == alias {
            name
        } else {
            format!("{name} {alias}")
        };
        Some(Self { function, field })
    }
    pub(in super::super) fn render(self, node: &Node) -> Option<Vec<String>> {
        let (Node::Values { .. }, Node::Filter { input, predicates }, top) =
            singleton::nested(node)?
        else {
            return None;
        };
        if !top.lateral
            || !matches!(top.output, JoinOutput::PreserveLeft { .. })
            || !top.predicates.is_empty()
        {
            return None;
        }
        let Node::Join {
            outer,
            inner: Inner::Query(f),
            condition,
            method:
                JoinMethod::HashPairs {
                    build_left: true,
                    keys,
                    ..
                },
        } = input.as_ref()
        else {
            return None;
        };
        if !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            || !matches!(**outer, Node::Values { .. })
            || !matches!(f.root, Node::FunctionScan { .. })
        {
            return None;
        }
        let [(key, _)] = keys.as_slice() else {
            return None;
        };
        let [pred] = predicates.as_slice() else {
            return None;
        };
        let (a, b) = match pred.kind() {
            Kind::Call {
                function,
                arguments,
                ..
            } if function.comparison() == Some(query::Comparison::Eq) => {
                let [a, b] = arguments.as_ref() else {
                    return None;
                };
                (a, b)
            }
            Kind::NativeCompare(query::Comparison::Eq, _, a, b) => (a, b),
            _ => return None,
        };
        let mut lines = vec!["Nested Loop Left Join".into()];
        child(&mut lines, vec![r#"Values Scan on "*VALUES*""#.into()]);
        let mut hash = vec![
            "Hash Right Join".into(),
            format!(
                r#"  Hash Cond: ({} = "*VALUES*_1".column{})"#,
                self.field,
                key.0 + 1
            ),
            format!("  Filter: ({} = {})", column(a)?, column(b)?),
        ];
        child(
            &mut hash,
            vec![format!("Function Scan on {}", self.function)],
        );
        let mut build = vec!["Hash".into()];
        child(&mut build, vec![r#"Values Scan on "*VALUES*_1""#.into()]);
        child(&mut hash, build);
        child(&mut lines, hash);
        Some(lines)
    }
}
