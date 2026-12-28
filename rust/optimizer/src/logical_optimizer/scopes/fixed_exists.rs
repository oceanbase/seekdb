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

//! Factor a correlated EXISTS when every equality is anchored by an
//! integer literal. Both sides then have independent scan restrictions.
use crate::logical_plan::scope::{Operand, Scope};
use query::{ColumnRef, Comparison, Expr, Predicate, Var};

pub struct Restrictions {
    pub outer: Vec<Vec<Predicate>>,
    pub inner: Vec<Predicate>,
}

fn column(e: &Expr) -> Option<(bool, &Var)> {
    match e {
        Expr::OuterColumn {
            levels: 1,
            value: ColumnRef::Column(v),
        } => Some((true, v)),
        Expr::Column(ColumnRef::Column(v)) if v.relation.0 == 0 => Some((false, v)),
        _ => None,
    }
}

pub fn restrictions(tests: &[Predicate], width: usize) -> Option<Restrictions> {
    if !(1..=2).contains(&width) || tests.len() > 32 {
        return None;
    }
    let mut anchors = vec![];
    let mut links = vec![];
    for p in tests {
        let Predicate::Compare {
            left,
            right,
            operator,
            ..
        } = p
        else {
            return None;
        };
        let ty = left.sql_type()?;
        if operator.operation() != Some(Comparison::Eq)
            || !operator.is_immutable()
            || !ty.is_signed_integer()
            || right.sql_type()?.oid() != ty.oid()
        {
            return None;
        }
        match (left, right) {
            (Expr::SignedInteger { .. }, e) | (e, Expr::SignedInteger { .. }) => {
                anchors.push((column(e)?, p))
            }
            _ => match (column(left)?, column(right)?) {
                ((true, a), (false, b)) | ((false, b), (true, a)) => links.push((a, b)),
                _ => return None,
            },
        }
    }
    if anchors.len() != links.len() || links.is_empty() {
        return None;
    }
    let mut outer = vec![Vec::new(); width];
    let mut inner = vec![];
    for (parent, child) in links {
        let pos = anchors
            .iter()
            .position(|((outer, v), _)| *v == if *outer { parent } else { child })?;
        let (_, anchor) = anchors.remove(pos);
        let local = |v: &Var| {
            let mut v = v.clone();
            v.relation.0 = 0;
            let mut p = anchor.clone();
            p.for_each_child_mut(|e| {
                if column(e).is_some() {
                    *e = Expr::Column(ColumnRef::Column(v.clone()))
                }
            });
            p
        };
        outer.get_mut(parent.relation.0)?.push(local(parent));
        inner.push(local(child));
    }
    if outer.iter().any(Vec::is_empty) {
        return None;
    }
    Some(Restrictions { outer, inner })
}

pub fn prove(q: &Scope<'_>) -> Option<Restrictions> {
    let [child] = q.apply.as_slice() else {
        return None;
    };
    let plain = |r: &Operand<'_>| matches!(r,Operand::Scan(t) if t.sampling.is_none() && t.index_hints.is_none());
    if !matches!(q.predicates.as_slice(),[Predicate::Exists{query:Expr::Subquery{index:0,..},negated:false}])
        || !q.input.operands.iter().all(plain) || q.locks_rows() || q.group.is_some()
        || q.input.joins.nodes.iter().any(|(_,n)|matches!(n,query::Source::Join{kind,conditions,keys,..} if *kind!=query::JoinKind::Inner || !conditions.is_empty() || !keys.is_empty()))
        || !super::simple_subquery(child) || !super::simple_exists_projection(child)
        || child.input.operands.len()!=1 || !plain(&child.input.operands[0]) || !child.definitions.is_empty()
        || q.output.columns.iter().any(|t|!matches!(t.expression,Expr::Column(ColumnRef::Column(_))))
    {return None;}
    restrictions(&child.predicates, q.input.operands.len())
}
