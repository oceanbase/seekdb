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

//! Explain a parameterized partition append below a local hash join.
use super::super::quote;
use super::*;
use query::Predicate;

pub(in crate::session::explain) struct Labels {
    driver: Range,
    partitioned: Range,
    probe: Range,
    sort: String,
    output: String,
    local: String,
    key: String,
    parent: String,
}

fn field(e: &Expr, position: usize) -> Option<&query::Var> {
    let Expr::Column(ColumnRef::Column(v)) = e else {
        return None;
    };
    (v.relation.0 == position).then_some(v)
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [driver, RangeTableEntry::Derived {
            query: sub,
            lateral: true,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let [part, probe] = sub.relations.as_slice() else {
            return None;
        };
        let [order] = q.order.as_slice() else {
            return None;
        };
        let Source::Join {
            kind: JoinKind::Left,
            conditions,
            ..
        } = q.sources.single_root()?
        else {
            return None;
        };
        let [Predicate::Compare { left, right, .. }] = conditions.as_slice() else {
            return None;
        };
        let (parent, local) = if field(left, 0).is_some() {
            (left, right)
        } else {
            (right, left)
        };
        let ColumnIdentity::Output(k) = field(local, 1)?.identity else {
            return None;
        };
        let base = &sub.projection.get(k.0)?.expression;
        let filtered = field(base, 0)?;
        // One field is shown for both the hash build and each leaf filter.
        // A different join key needs a wider build projection.
        let Source::Join { conditions, .. } = sub.sources.single_root()? else {
            return None;
        };
        let [Predicate::Compare { left, right, .. }] = conditions.as_slice() else {
            return None;
        };
        if field(left, 0).or_else(|| field(right, 0))?.identity != filtered.identity {
            return None;
        }
        let key = r.plan_term(Some(q), sub, base, true).ok()?;
        let mut needed = vec![key.clone()];
        let mut out = Vec::new();
        for target in &q.projection {
            let e = &target.expression;
            if let Some(v) = field(e, 1) {
                let ColumnIdentity::Output(i) = v.identity else {
                    return None;
                };
                let value = &sub.projection.get(i.0)?.expression;
                let mut wider = false;
                value.clone().substitute_columns(&mut |v, level| {
                    wider |= level == 0 && v.relation.0 == 0 && v.identity != filtered.identity;
                    None
                });
                if wider {
                    return None;
                }
                let name = r.plan_term(Some(q), sub, value, true).ok()?;
                if !needed.contains(&name) {
                    needed.push(name.clone())
                }
                out.push(if matches!(value, Expr::Column(_)) {
                    name
                } else {
                    format!("({name})")
                });
            } else {
                field(e, 0)?;
                out.push(r.plan_term(None, q, e, true).ok()?);
            }
        }
        let sort = r.plan_term(None, q, &order.expression, true).ok()?;
        if !out.contains(&sort) {
            out.push(sort.clone())
        }
        Some(Self {
            driver: Range::new(driver)?,
            partitioned: Range::new(part)?,
            probe: Range::new(probe)?,
            sort,
            output: out.join(", "),
            local: needed.join(", "),
            key,
            parent: r.plan_term(None, q, parent, true).ok()?,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Sort {
            input,
            keys,
            presorted: 0,
            ..
        } = node
        else {
            return None;
        };
        if !matches!(keys.as_slice(),[k] if !k.descending && !k.nulls_first) {
            return None;
        }
        let (driver, local, c) = singleton::nested(project(input))?;
        if !c.lateral
            || !matches!(c.output, JoinOutput::PreserveLeft { .. })
            || !c.predicates.is_empty()
        {
            return None;
        }
        let Node::BindOuter { input } = project(local) else {
            return None;
        };
        let Node::Join {
            outer,
            inner: Inner::Table(table),
            method:
                JoinMethod::HashPairs {
                    keys,
                    build_left: true,
                    ..
                },
            ..
        } = &**input
        else {
            return None;
        };
        let [(build, probe)] = keys.as_slice() else {
            return None;
        };
        let Node::Append { children } = &**outer else {
            return None;
        };
        let mut append = vec!["Append".into()];
        for (i, child_node) in children.iter().enumerate() {
            let Node::Filter { input, predicates } = project(child_node) else {
                return None;
            };
            let Node::BindOuter { input } = input.as_ref() else {
                return None;
            };
            if predicates.len() != 1 {
                return None;
            }
            let leaf = Range {
                schema: self.partitioned.schema.clone(),
                alias: format!("{}_{}", self.partitioned.alias, i + 1),
            };
            let name = ordered::input_name(access, input, build.0)?;
            let field = format!("{}.{name}", quote(leaf.alias.clone()));
            child(
                &mut append,
                vec![
                    leaf.path(access, input, true)?,
                    format!("  Output: {field}"),
                    format!("  Filter: ({} = {field})", self.parent),
                ],
            );
        }
        let mut hash = vec!["Hash".into(), format!("  Output: {}", self.key)];
        child(&mut hash, append);
        let probe_key =
            super::super::joined_membership::column(&self.probe, access, table, probe.0)?;
        let mut joined = vec![
            "Hash Join".into(),
            format!("  Output: {}", self.local),
            format!("  Hash Cond: ({probe_key} = {})", self.key),
        ];
        child(
            &mut joined,
            vec![
                self.probe.scan(access, table, true)?,
                format!(
                    "  Output: {}",
                    parameterized::scan_fields(&self.probe, access, table)?
                ),
            ],
        );
        child(&mut joined, hash);
        let output = format!("  Output: {}", self.output);
        let loop_node = scope::join(
            "Nested Loop Left Join",
            Some(output.clone()),
            parameterized::scan(&self.driver, access, driver)?,
            joined,
        );
        let mut lines = vec!["Sort".into(), output, format!("  Sort Key: {}", self.sort)];
        child(&mut lines, loop_node);
        Some(lines)
    }
}
