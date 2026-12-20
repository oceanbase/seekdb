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

//! Labels for a grouped outer join. Keep the SQL ranges in binding order
//! and follow the executor's build side when showing the hash inputs.
use super::*;
use query::ColumnRef;

pub(in crate::session::explain) struct Labels {
    ranges: [Range; 2],
    keys: [String; 2],
    group: Vec<String>,
    order: Vec<String>,
    output: Vec<String>,
    sorted: Vec<String>,
    join: Vec<String>,
    build: Vec<String>,
    probe: Vec<String>,
    verbose: bool,
}

fn strip_projection(mut node: &Node) -> &Node {
    while let Node::Projection { input, .. } = node {
        node = input;
    }
    node
}

impl Labels {
    pub(super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        let grouping = q.grouping.as_ref()?;
        let [l, r] = q.relations.as_slice() else {
            return None;
        };
        let Source::Join {
            kind: query::JoinKind::Left,
            conditions,
            ..
        } = q.sources.single_root()?
        else {
            return None;
        };
        if !q.filter.is_empty() || !q.having.is_empty() || q.options.distinct {
            return None;
        }
        let [Predicate::Compare {
            operator,
            left: a @ Expr::Column(ColumnRef::Column(x)),
            right: b @ Expr::Column(ColumnRef::Column(y)),
            ..
        }] = conditions.as_slice()
        else {
            return None;
        };
        if x.relation == y.relation
            || codegen::key_comparison(*operator) != Some(query::Comparison::Eq)
        {
            return None;
        }
        let ranges = [Range::new(l)?, Range::new(r)?];
        let term = |e: &Expr| resolver.plan_term(None, q, e, true).ok();
        let mut keys = [term(a)?, term(b)?];
        if x.relation.0 != 0 {
            keys.swap(0, 1);
        }
        let key_label = |e: &Expr| match e {
            Expr::OutputRef { index, .. } => term(&q.projection.get(index.0)?.expression),
            _ => term(e),
        };
        let group = grouping
            .keys
            .iter()
            .map(|k| key_label(&k.expression))
            .collect::<Option<Vec<_>>>()?;
        let order = q
            .order
            .iter()
            .map(|k| {
                let mut s = key_label(&k.expression)?;
                if k.descending {
                    s.push_str(" DESC");
                }
                if k.nulls_first != k.descending {
                    s.push_str(if k.nulls_first {
                        " NULLS FIRST"
                    } else {
                        " NULLS LAST"
                    });
                }
                Some(s)
            })
            .collect::<Option<Vec<_>>>()?;
        let (mut output, mut sorted, mut join, mut build, mut probe) =
            (vec![], vec![], vec![], vec![], vec![]);
        if verbose {
            let mut vars = vec![];
            for target in &q.projection {
                let expr = &target.expression;
                let label = term(expr)?;
                sorted.push(if expr.contains_aggregate() {
                    format!("({label})")
                } else {
                    label.clone()
                });
                output.push(label);
                expr.clone().substitute_columns(&mut |v, level| {
                    if level == 0 && !vars.contains(&v) {
                        vars.push(v);
                    }
                    None
                });
            }
            for var in vars {
                let on_left = var.relation.0 == 0;
                let label = term(&Expr::Column(ColumnRef::Column(var)))?;
                if on_left && !build.contains(&label) {
                    build.push(label.clone());
                }
                if !join.contains(&label) {
                    join.push(label);
                }
            }
            if !build.contains(&keys[0]) {
                build.push(keys[0].clone());
            }
            let alias = quote(ranges[1].alias.clone());
            probe = resolver
                .plan_attributes(r.named_table()?.id)
                .ok()?
                .into_iter()
                .map(|n| format!("{alias}.{n}"))
                .collect();
        }
        Some(Self {
            ranges,
            keys,
            group,
            order,
            output,
            sorted,
            join,
            build,
            probe,
            verbose,
        })
    }

    pub(super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let mut node = strip_projection(node);
        let mut lines = Vec::new();
        let output = |lines: &mut Vec<String>, pad: &str, fields: &[String]| {
            if self.verbose && !fields.is_empty() {
                lines.push(format!("{pad}  Output: {}", fields.join(", ")));
            }
        };
        let (prefix, pad) = if !self.order.is_empty() {
            let Node::Sort { input, .. } = node else {
                return None;
            };
            lines.push("Sort".into());
            output(&mut lines, "", &self.sorted);
            lines.push(format!("  Sort Key: {}", self.order.join(", ")));
            node = strip_projection(input);
            ("  ->  ", "      ")
        } else {
            ("", "")
        };
        let Node::Aggregate {
            input,
            hashed: true,
            keys,
            ..
        } = node
        else {
            return None;
        };
        if keys.len() != self.group.len() {
            return None;
        }
        let Node::Join {
            outer,
            inner: Inner::Table(rhs),
            method: plan::JoinMethod::HashPairs {
                build_left: true, ..
            },
            condition,
            ..
        } = strip_projection(input)
        else {
            return None;
        };
        if condition.left_nulls.is_some() {
            return None;
        }
        let build = self.ranges[0].scan(access, base(outer)?, self.verbose)?;
        let probe = self.ranges[1].scan(access, rhs, self.verbose)?;
        lines.push(format!("{prefix}HashAggregate"));
        output(&mut lines, pad, &self.output);
        lines.push(format!("{pad}  Group Key: {}", self.group.join(", ")));
        lines.push(format!("{pad}  ->  Hash Right Join"));
        let pad = format!("{pad}      ");
        output(&mut lines, &pad, &self.join);
        lines.push(format!(
            "{pad}  Hash Cond: ({} = {})",
            self.keys[1], self.keys[0]
        ));
        lines.push(format!("{pad}  ->  {probe}"));
        output(&mut lines, &format!("{pad}      "), &self.probe);
        lines.push(format!("{pad}  ->  Hash"));
        output(&mut lines, &format!("{pad}      "), &self.build);
        lines.push(format!("{pad}        ->  {build}"));
        output(&mut lines, &format!("{pad}            "), &self.build);
        Some(lines)
    }
}
