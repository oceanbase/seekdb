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

//! A WHERE condition on a projected boolean can require successful matches
//! through several LEFT JOINs. Prove this through AND and a final strict
//! key test before removing any null extension. Use ordinary inner joins,
//! so duplicate matches still contribute their full multiplicity.
use crate::logical_plan::scope::{Operand as Entry, Scope};
use query::{ColumnIdentity, ColumnRef, Comparison, Expr, JoinKind, LogicalOperator, Predicate, RelationIndex, Source, SourceId, Var};

struct Proof {
    seed: usize,
    edges: Vec<Predicate>,
    gates: Vec<Var>,
}

fn var(e: &Expr) -> Option<&Var> {
    match e {
        Expr::Column(ColumnRef::Column(v)) => Some(v),
        Expr::Predicate(p) => match &**p {
            Predicate::Truth(e) => var(e),
            _ => None,
        },
        _ => None,
    }
}
fn projected(v: &Var) -> Option<usize> {
    let ColumnIdentity::Output(id) = v.identity else {
        return None;
    };
    (v.relation.0 == 1).then_some(id.0)
}
fn plain(q: &Scope<'_>) -> bool {
    super::simple_subquery(q)
        && !q.output.distinct
        && !q.input.straight
        && q.definitions.is_empty()
        && matches!(q.input.operands.first(),Some(Entry::Scan(t)) if t.sampling.is_none() && t.index_hints.is_none())
}
fn seed(p: &Predicate) -> bool {
    let Predicate::Compare {
        operator,
        left,
        right,
        ..
    } = p
    else {
        return false;
    };
    let (Some(v), Expr::SignedInteger { .. }) = (var(left), right) else {
        return false;
    };
    operator.operation() == Some(Comparison::Eq)
        && operator.is_immutable()
        && v.relation.0 == 0
        && v.column_type.sql_type.is_signed_integer()
}

fn equality(q: &Scope<'_>, child: &Scope<'_>, i: usize) -> Option<(Predicate, Var)> {
    let Source::Join {
        kind: JoinKind::Left,
        conditions,
        keys,
        left,
        right,
        ..
    } = q.input.joins.single_root()?
    else {
        return None;
    };
    if !keys.is_empty()
        || !matches!(q.input.joins.get(*left), Some(Source::Table(RelationIndex(0))))
        || !matches!(q.input.joins.get(*right), Some(Source::Table(RelationIndex(1))))
    {
        return None;
    }
    let [Predicate::Compare {
        operator,
        comparison_type,
        left,
        right,
    }] = conditions.as_slice()
    else {
        return None;
    };
    if operator.operation() != Some(Comparison::Eq) || !operator.is_immutable() {
        return None;
    }
    let (a, b) = (var(left)?, var(right)?);
    let (a, b) = if a.relation.0 == 0 { (a, b) } else { (b, a) };
    let mut key = var(&child.output.columns.get(projected(b)?)?.expression)?.clone();
    if a.relation.0 != 0
        || key.relation.0 != 0
        || a.catalog_id().is_none()
        || key.catalog_id().is_none()
        || a.column_type.sql_type != key.column_type.sql_type
        || !key.column_type.sql_type.is_signed_integer()
    {
        return None;
    }
    let mut from = a.clone();
    from.relation = RelationIndex(i);
    key.relation = RelationIndex(i + 1);
    Some((
        Predicate::Compare {
            operator: *operator,
            comparison_type: *comparison_type,
            left: Expr::Column(ColumnRef::Column(from)),
            right: Expr::Column(ColumnRef::Column(key.clone())),
        },
        key,
    ))
}

fn prove(mut q: &Scope<'_>) -> Option<Proof> {
    if q.predicates.len() != 2
        || !plain(q)
        || !q
            .output.columns
            .iter()
            .all(|p| matches!(&p.expression,Expr::Column(ColumnRef::Column(v)) if v.relation.0==0))
    {
        return None;
    }
    let seed = q.predicates.iter().position(seed)?;
    let Predicate::Truth(test) = &q.predicates[1 - seed] else {
        return None;
    };
    let mut flag = projected(var(test)?)?;
    let mut path = Proof {
        seed,
        edges: vec![],
        gates: vec![],
    };
    loop {
        let [_, Entry::Derived {
            query: child,
            lateral: false,
            snapshot: None,
            hybrid_search: false,
            ..
        }] = q.input.operands.as_slice()
        else {
            return None;
        };
        if !plain(child)
            || !child.predicates.is_empty()
            || child.output.columns.iter().enumerate().any(|(i, t)| {
                i != flag && !matches!(t.expression, Expr::Column(ColumnRef::Column(_)))
            })
        {
            return None;
        }
        let (edge, key) = equality(q, child, path.edges.len())?;
        path.edges.push(edge);
        let Expr::Predicate(p) = &child.output.columns.get(flag)?.expression else {
            return None;
        };
        match &**p {
            Predicate::NullTest {
                operand,
                negated: true,
                row_width: None,
            } if child.input.operands.len() == 1 => {
                let test = var(operand)?;
                if test.relation.0 != 0 || test.identity != key.identity {
                    return None;
                }
                return Some(path);
            }
            Predicate::Logical {
                operator: LogicalOperator::And,
                operands,
            } => {
                let mut nested = None;
                for term in operands {
                    let mut v = var(term)?.clone();
                    if v.relation.0 == 0 && v.catalog_id().is_some() {
                        v.relation = RelationIndex(path.edges.len());
                        path.gates.push(v);
                    } else if nested.replace(projected(&v)?).is_some() {
                        return None;
                    }
                }
                flag = nested?;
                q = child;
            }
            _ => return None,
        }
    }
}

pub(super) fn pull_up(q: &mut Scope<'_>) {
    let Some(path) = prove(q) else { return };
    q.predicates.remove(1 - path.seed);
    let mut relations = std::mem::take(&mut q.input.operands);
    q.input.joins.nodes.clear();
    let mut root = SourceId(0);
    q.input.joins
        .nodes
        .push((root, Source::Table(RelationIndex(0))));
    let n = path.edges.len();
    for (i, edge) in path.edges.into_iter().enumerate() {
        let Some(Entry::Derived { query: child, .. }) = relations.pop() else {
            unreachable!()
        };
        relations.extend(child.input.operands);
        let right = SourceId(2 * i + 1);
        let id = SourceId(2 * i + 2);
        let mut conditions = vec![edge];
        if i + 1 == n && !path.gates.is_empty() {
            let mut operands = path
                .gates
                .iter()
                .map(|v| Expr::Column(ColumnRef::Column(v.clone())))
                .collect::<Vec<_>>();
            // A successful strict equality implies that the terminal
            // witness key is non-null. Keep the local boolean operands.
            operands.push(Expr::Boolean(true));
            conditions.push(Predicate::Logical {
                operator: LogicalOperator::And,
                operands,
            });
        }
        q.input.joins
            .nodes
            .push((right, Source::Table(RelationIndex(i + 1))));
        q.input.joins.nodes.push((
            id,
            Source::Join {
                kind: JoinKind::Inner,
                left: root,
                right,
                conditions,
                keys: vec![],
                using_alias: None,
            },
        ));
        root = id;
    }
    q.input.joins.roots = vec![root];
    q.input.operands = relations;
}
