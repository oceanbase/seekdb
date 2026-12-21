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

//! Explain a lateral record after its singleton inputs have been folded.
//! Preserve the input scopes when naming the fields of the reconstructed row.
use super::*;
use query::{ColumnIdentity, RelationIndex};

pub(in crate::session::explain) struct Lateral {
    left: Scan,
    right: Option<Range>,
    suffix: Option<Scan>,
    record: String,
    clauses: Vec<String>,
    targets: Vec<String>,
    subplan: bool,
}

fn record_ref(e: &Expr) -> bool {
    matches!(
        e,
        Expr::Call {
            function: Function::WholeRow(RelationIndex(1), 0),
            ..
        }
    )
}

pub(in super::super) fn fields(resolver: catalog::Resolver<'_, '_>, q: &Query<'_>, child: &Query<'_>) -> Option<String> {
    let fields = child
        .projection
        .iter()
        .map(|target| {
            let e = &target.expression;
            if let Expr::Column(ColumnRef::Column(var)) = e {
                if let (ColumnIdentity::Output(i), RangeTableEntry::Derived { query: source, .. }) =
                    (var.identity, child.relations.get(var.relation.0)?)
                {
                    let value = &source.projection.get(i.0)?.expression;
                    return resolver
                        .scan_terms(&[q, child], source, value, None, &[])
                        .ok()
                        .map(|(v, _)| v);
                }
            }
            resolver.plan_term(Some(q), child, e, true).ok()
        })
        .collect::<Option<Vec<_>>>()?;
    Some(format!("ROW({})", fields.join(", ")))
}

impl Lateral {
    pub(in super::super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
    ) -> Option<Self> {
        let [first, RangeTableEntry::Derived {
            query: child,
            lateral: true,
            joined: true,
            ..
        }, rest @ ..] = q.relations.as_slice()
        else {
            return None;
        };
        let Source::Join {
            kind: JoinKind::Left,
            conditions,
            ..
        } = q.sources.get(*q.sources.roots.first()?)?
        else {
            return None;
        };
        if child.projection.is_empty() || !child.filter.is_empty() || child.relations.len() != 2 {
            return None;
        }
        let record = fields(resolver, q, child)?;
        let subplan = match q.subqueries.as_slice() {
            [] => false,
            [s] if s.relations.is_empty()
                && s.filter.is_empty()
                && s.projection.len() == 1
                && text_row(&s.projection[0].expression, 1) =>
            {
                true
            }
            _ => return None,
        };
        let mut used = subplan;
        let mut targets = vec![];
        for target in &q.projection {
            let label = match &target.expression {
                Expr::Subquery { index: 0, .. } if subplan => "(SubPlan expr_1)".into(),
                e if record_ref(e) => {
                    used = true;
                    format!("({record})")
                }
                Expr::Predicate(p) => {
                    let Predicate::NullTest { operand, negated } = &**p else {
                        return None;
                    };
                    if !record_ref(operand) {
                        return None;
                    }
                    used = true;
                    let test = if *negated { "IS NOT NULL" } else { "IS NULL" };
                    format!("(({record}) {test})")
                }
                Expr::Column(ColumnRef::Column(v)) if v.relation.0 == 0 => {
                    resolver.plan_term(None, q, &target.expression, true).ok()?
                }
                _ => return None,
            };
            targets.push(label);
        }
        if !used {
            return None;
        }
        let left = Scan {
            range: Range::new(first)?,
            filters: q
                .filter
                .iter()
                .map(|p| predicate_label(resolver, q, p, true))
                .collect::<Option<_>>()?,
        };
        let suffix = match rest {
            [] => None,
            [entry] => Some(Scan {
                range: Range::new(entry)?,
                filters: vec![],
            }),
            _ => return None,
        };
        let mut bases = child.relations.iter().filter_map(Range::new);
        let right = bases.next();
        if bases.next().is_some() {
            return None;
        }
        let clauses = conditions
            .iter()
            .map(|p| {
                resolver
                    .expanded_plan_term(q, &Expr::Predicate(Box::new(p.clone())), true)
                    .ok()
            })
            .collect::<Option<_>>()?;
        Some(Self {
            left,
            right,
            suffix,
            record,
            clauses,
            targets,
            subplan,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, root: &Node) -> Option<Vec<String>> {
        let mut tree = Tree {
            lines: vec![],
            pad: String::new(),
            verbose: true,
        };
        let mut n = strip(root);
        if let Node::Sort { keys, input, .. } = n {
            let outputs = self
                .targets
                .iter()
                .map(|s| {
                    if s.starts_with("(SubPlan ") {
                        format!("({s})")
                    } else {
                        s.clone()
                    }
                })
                .collect::<Vec<_>>();
            tree.node("Sort", &outputs);
            tree.attr("Sort Key", &ordered::Labels::keys(&outputs, keys)?);
            n = strip(input);
        }
        if self.subplan {
            let Node::ScalarApply { outer, probes } = n else {
                return None;
            };
            let [probe] = probes.as_slice() else {
                return None;
            };
            if !matches!(probe.kind, ProbeKind::Scalar)
                || !matches!(strip(&probe.input),Node::BindOuter{input} if matches!(**input,Node::OneRow))
            {
                return None;
            }
            n = strip(outer);
        }
        let suffix = if let Some(scan) = self.suffix {
            let Node::Join {
                outer,
                inner: Inner::Table(table),
                method: JoinMethod::NestedLoop { probe: None },
                condition,
            } = n
            else {
                return None;
            };
            if !condition.predicates.is_empty() || !matches!(condition.output, JoinOutput::Matches)
            {
                return None;
            }
            tree.node("Nested Loop", &self.targets);
            n = strip(outer);
            Some((tree.pad.len(), scan, table))
        } else {
            None
        };
        let Node::Join {
            outer,
            inner: Inner::Query(rhs),
            method: JoinMethod::NestedLoop { probe: None },
            condition,
        } = n
        else {
            return None;
        };
        if !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            || condition.left_nulls.is_some()
        {
            return None;
        }
        tree.node("Nested Loop Left Join", &self.targets);
        let (local, join) = if condition.predicates.is_empty() {
            (self.clauses.as_slice(), &[][..])
        } else if condition.predicates.len() == self.clauses.len() {
            (&[][..], self.clauses.as_slice())
        } else {
            return None;
        };
        tree.filter("Join Filter", join);
        let level = tree.pad.len();
        self.left.emit(access, &mut tree, outer)?;
        tree.pad.truncate(level);
        let output = std::slice::from_ref(&self.record);
        if condition.reuse == InnerReuse::Empty {
            tree.node("Result", output);
            if let Some(range) = self.right {
                tree.attr("Replaces", &format!("Scan on {}", quote(range.alias)));
            }
            tree.attr("One-Time Filter", "false");
        } else {
            if !condition.lateral {
                return None;
            }
            let mut child = strip(&rhs.root);
            if let Node::Filter { input, predicates } = child {
                if local.len() != predicates.len() {
                    return None;
                }
                child = input;
            } else if !local.is_empty() {
                return None;
            }
            let Node::BindOuter { input } = child else {
                return None;
            };
            match self.right {
                Some(range) => tree.node(&range.scan(access, base(input)?, true)?, output),
                None if matches!(**input, Node::OneRow) => tree.node("Result", output),
                _ => return None,
            }
            tree.filter("Filter", local);
        }
        if let Some((level, scan, table)) = suffix {
            tree.pad.truncate(level);
            scan.table(access, &mut tree, table)?;
        }
        if self.subplan {
            tree.pad.truncate(level);
            tree.lines.push(format!("{}  SubPlan expr_1", tree.pad));
            tree.pad.push_str("  ");
            tree.node("Result", &[format!("(({}))::text", self.record)]);
        }
        Some(tree.lines)
    }
}
