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

//! Check FULL JOIN keys while the two range-table subtrees are still available.
use query::{
    ColumnRef, Comparison, Expr, Function, JoinKind, Predicate, Query, Source, SourceId, Sources,
};

struct Input {
    tables: Vec<query::RelationIndex>,
    merged: Vec<usize>,
}

impl Input {
    fn collect(tree: &Sources<Predicate>, root: SourceId) -> Self {
        let mut input = Input {
            tables: Vec::new(),
            merged: Vec::new(),
        };
        let mut pending = vec![root];
        while let Some(id) = pending.pop() {
            match tree.get(id) {
                Some(Source::Table(i)) => input.tables.push(*i),
                Some(Source::Join {
                    left, right, keys, ..
                }) => {
                    pending.extend([*left, *right]);
                    input.merged.extend(
                        keys.iter()
                            .filter_map(|k| Some(k.coalesced.as_ref()?.index)),
                    );
                }
                None => {}
            }
        }
        input
    }

    fn references(&self, e: &Expr) -> bool {
        match e {
            Expr::Column(ColumnRef::Column(c)) => self.tables.contains(&c.relation),
            Expr::Column(ColumnRef::Coalesced { index, .. }) => self.merged.contains(index),
            Expr::Call {
                function: Function::WholeRow(i, 0),
                ..
            } => self.tables.contains(i),
            _ => e.any_child(|c| self.references(c)),
        }
    }

    fn null_extended(&self, e: &Expr) -> bool {
        match e {
            Expr::Column(_) => self.references(e),
            Expr::Call {
                function, operands, ..
            } => {
                let strict = match function {
                    Function::Procedure(proc) => {
                        proc.null_behavior == sql_types::postgres::routines::NullBehavior::Strict
                    }
                    Function::Cast | Function::Field(_) | Function::ArrayElement => true,
                    _ => false,
                };
                strict && operands.iter().any(|arg| self.null_extended(arg))
            }
            _ => false,
        }
    }

    fn rejected_by(&self, p: &Predicate) -> bool {
        let strict = |e: &Expr| self.null_extended(e);
        match p {
            Predicate::NullTest { row_width: None,
                operand,
                negated: true,
            } => strict(operand),
            Predicate::Compare { left, right, operator, .. } => {
                let strict_op = match operator {
                    query::ComparisonOperator::Catalog(proc) => proc.null_behavior.is_strict(),
                    query::ComparisonOperator::Native(op) => *op != Comparison::NullSafeEq,
                    _ => false,
                };
                strict_op && (strict(left) || strict(right))
            }
            Predicate::Truth(e) => strict(e),
            _ => false,
        }
    }
}

// A strict restriction above the join discards a null-extended side, so
// the executor can use an ordinary outer join even without an equality.
fn reducible(q: &Query<'_>, mut id: SourceId, a: &Input, b: &Input) -> bool {
    let rejects = |p: &Predicate| a.rejected_by(p) || b.rejected_by(p);
    if q.filter.iter().any(rejects) {
        return true;
    }
    while let Some((parent, kind, left, conditions)) =
        q.sources.nodes.iter().find_map(|(i, s)| match s {
            Source::Join {
                kind,
                left,
                right,
                conditions,
                ..
            } if *left == id || *right == id => Some((*i, *kind, *left, conditions)),
            _ => None,
        })
    {
        if (kind == JoinKind::Inner
            || (kind == JoinKind::Left && id != left)
            || (kind == JoinKind::Right && id == left))
            && conditions.iter().any(rejects)
        {
            return true;
        }
        id = parent;
    }
    false
}

/// Only columns beneath a null-supplying join input can gain NULLs.
pub(super) fn nulls_relation(q: &Query<'_>, relation: query::RelationIndex) -> bool {
    q.sources.nodes.iter().any(|(_, node)| {
        let Source::Join { left, right, kind, .. } = node else { return false };
        let contains = |id| Input::collect(&q.sources, id).tables.contains(&relation);
        (matches!(kind, JoinKind::Left | JoinKind::Full) && contains(*right))
            || (matches!(kind, JoinKind::Right | JoinKind::Full) && contains(*left))
    })
}

pub(super) fn rejects_nulls(q: &Query<'_>, id: SourceId, filter: &Predicate) -> bool {
    Input::collect(&q.sources, id).rejected_by(filter)
}

// SQL joinability does not require byte-compatible physical keys. A
// stable cross-type equality can use the full predicate on every pair.
fn join_equality(op: query::ComparisonOperator) -> bool {
    use sql_types::postgres::builtins::{operator, OperatorName};
    use sql_types::postgres::routines::Volatility;
    match op {
        query::ComparisonOperator::Native(Comparison::Eq) => true,
        query::ComparisonOperator::Catalog(proc) => {
            proc.volatility != Volatility::Volatile && proc.operator.and_then(operator).is_some_and(|entry| {
                entry.procedure.oid == proc.oid && matches!(entry.name, OperatorName::Comparison(Comparison::Eq))
            })
        }
        _ => false,
    }
}

#[derive(Debug)]
pub struct UnsupportedFullJoin;

impl From<UnsupportedFullJoin> for error::Error {
    fn from(_: UnsupportedFullJoin) -> Self {
        sql_error::Diagnostic::error(
            sql_error::SqlState::FEATURE_NOT_SUPPORTED,
            "FULL JOIN is only supported with merge-joinable or hash-joinable join conditions",
        ).into()
    }
}

pub(super) fn validate(q: &Query<'_>) -> Result<(), UnsupportedFullJoin> {
    for (id, source) in &q.sources.nodes {
        let Source::Join {
            kind: JoinKind::Full,
            left,
            right,
            conditions,
            keys,
            ..
        } = source
        else {
            continue;
        };
        if !keys.is_empty()
            || conditions
                .iter()
                .all(|p| !p.any_child(Expr::depends_on_row))
        {
            continue;
        }
        let a = Input::collect(&q.sources, *left);
        let b = Input::collect(&q.sources, *right);
        let key = conditions.iter().any(|p| {
            let Predicate::Compare {
                operator,
                left,
                right,
                ..
            } = p
            else {
                return false;
            };
            if !join_equality(*operator) || left.is_volatile() || right.is_volatile() {
                return false;
            }
            let side = |e: &Expr| (a.references(e), b.references(e));
            matches!(
                (side(left), side(right)),
                ((true, false), (false, true)) | ((false, true), (true, false))
            )
        });
        if !key && !reducible(q, *id, &a, &b) {
            return Err(UnsupportedFullJoin);
        }
    }
    Ok(())
}
