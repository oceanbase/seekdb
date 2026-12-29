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

//! Select keys on the two logical inputs. A residual test must still be
//! evaluated before a preserved row is marked as matched.
use super::{JoinStrategy, Side, nested::Candidate};
use crate::physical_planner::scan::choose::Demand;
use crate::{LogicalOperator, Statistics, access};
use query::{ColumnRef, Expr, JoinKind, Predicate, Var};

pub enum MergeKeys {
    Pairs(Vec<(Var, Var)>),
    Using { left: Vec<Var>, right: Vec<Var> },
}

fn pair(term: &Predicate, base: usize, split: usize) -> Option<(Var, Var)> {
    let Predicate::Compare {
        left: Expr::Column(ColumnRef::Column(a)),
        right: Expr::Column(ColumnRef::Column(b)),
        operator,
        ..
    } = term
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(query::Comparison::Eq)
        || !a.column_type.sql_type.is_signed_integer()
        || !b.column_type.sql_type.is_signed_integer()
    {
        return None;
    }
    let (x, y) = if a.relation.0 < split { (a, b) } else { (b, a) };
    (x.relation.0 >= base && x.relation.0 < split && y.relation.0 >= split)
        .then(|| (x.clone(), y.clone()))
}
fn singleton(mut input: &LogicalOperator<'_>) -> bool {
    use LogicalOperator::*;
    while let Inline { input: child, .. } | Project { input: child, .. } = input {
        input = child;
    }
    matches!(input, OneRow)
}

// OFFSET 0 keeps the subquery boundary but does not discard the
// one projected row supplied by each invocation of the outer operand.
fn parameter_row(input: &LogicalOperator<'_>) -> bool {
    use LogicalOperator::*;
    let Inline { input, lateral: true, .. } = input else { return false };
    let row = match input.as_ref() {
        Limit { limit, input } if limit.offset == 0 && limit.count.is_none() => input.as_ref(),
        row => row,
    };
    matches!(row, Project { input, columns, .. }
        if matches!(**input, OneRow)
            && columns.iter().all(|field| !field.expression.contains_set_returning_call()))
}

/// Build on the single parameter row only when the join cannot
/// already probe the other input through an index.
pub(in crate::physical_planner) fn parameter_hash(
    node: &LogicalOperator<'_>,
    candidate: Candidate,
) -> Option<JoinStrategy> {
    use LogicalOperator::*;
    let Candidate { base, split, .. } = candidate;
    if base == 0 || split != base + 1 { return None; }
    let Join { left, right, kind: JoinKind::Inner | JoinKind::Full, conditions, on_probes, .. } = node
        else { return None };
    if !on_probes.is_empty() || !matches!(right.as_ref(), Scan { .. }) || !parameter_row(left) {
        return None;
    }
    let key = conditions.iter().find_map(|term| pair(term, base, split))?;
    Some(JoinStrategy::HashOn { build: Side::Left, keys: vec![key] })
}

fn computed(input: &LogicalOperator<'_>) -> bool {
    use LogicalOperator::*;
    let Inline {
        input,
        lateral: false,
        ..
    } = input
    else {
        return false;
    };
    matches!(input.as_ref(),Project{input,columns,..} if matches!(input.as_ref(),Scan{..}) &&
        columns.iter().any(|c|!matches!(c.expression,Expr::Column(_)) && c.expression.depends_on_row()))
}

pub(in crate::physical_planner) fn select<C: Statistics>(
    catalog: &C,
    node: &LogicalOperator<'_>,
    demand: Demand<'_>,
    candidate: Candidate,
) -> Option<JoinStrategy> {
    use LogicalOperator::*;
    let Join {
        left,
        right,
        conditions,
        kind,
        on_probes,
        ..
    } = node
    else {
        return None;
    };
    let methods = catalog.join_methods();
    let Candidate {
        probe, base, split, ..
    } = candidate;
    if !demand.ranges.is_empty() {
        return None;
    }
    let scan = matches!(right.as_ref(), Scan { .. });
    let full = *kind == JoinKind::Full;
    let right_join = *kind == JoinKind::Right;
    let hash = |keys| {
        Some(JoinStrategy::HashOn {
            build: Side::Right,
            keys,
        })
    };
    let prefix = candidate
        .driver_floor
        .zip(probe.right_rows)
        .is_some_and(|(left, right)| !super::super::cost::cheap_rescan(right) && left >= right);
    if *kind == JoinKind::Left && prefix && scan && !probe.prefer_merge && !conditions.is_empty() {
        if let Some(keys) = conditions
            .iter()
            .map(|test| pair(test, base, split))
            .collect::<Option<Vec<_>>>()
        {
            return hash(keys);
        }
    }
    if !full && !right_join
        || !on_probes.is_empty()
        || matches!(right.as_ref(), Inline { lateral: true, .. })
    {
        return None;
    }
    if full {
        if let [Predicate::Truth(Expr::Boolean(matches))] = conditions.as_slice() {
            return Some(JoinStrategy::ConstantFull(*matches));
        }
    }
    if demand.correlated || demand.startup {
        return None;
    }
    if methods.hash
        && right_join
        && base == 0
        && split > 1
        && scan
        && matches!(left.as_ref(), Join { .. })
        && !conditions.is_empty()
    {
        if let Some(keys) = conditions
            .iter()
            .map(|test| pair(test, base, split))
            .collect::<Option<Vec<_>>>()
        {
            return hash(keys);
        }
    }
    if methods.hash && full {
        if base == 0 && split > 1 && scan && conditions.len() > 1 {
            let mut keys = conditions.iter().filter_map(|p| pair(p, base, split));
            if let Some(key) = keys.next() {
                if keys.next().is_none() {
                    return hash(vec![key]);
                }
            }
        }
        let projection = split == 1
            && (computed(left) && (scan || computed(right))
                || singleton(left) && singleton(right)
                || scan
                    && matches!(left.as_ref(),Inline{input,..} if matches!(input.as_ref(),Project{input,..} if matches!(input.as_ref(),ScalarApply{..}))));
        if projection || base > 0 && split == base + 1 && singleton(right) {
            if let Some(key) = conditions.iter().find_map(|term| pair(term, base, split)) {
                return hash(vec![key]);
            }
        }
    }
    if methods.merge && catalog.sort_enabled() {
        return merge_keys(conditions, base, split).map(JoinStrategy::Merge);
    }
    None
}

pub fn merge_keys(conditions: &[Predicate], base: usize, split: usize) -> Option<MergeKeys> {
    fn columns(expr: &Expr, vars: &mut Vec<Var>) -> Option<()> {
        match expr {
            Expr::Coalesce { operands, .. } => {
                for operand in operands {
                    columns(operand, vars)?;
                }
            }
            Expr::Column(ColumnRef::Column(var)) => vars.push(var.clone()),
            _ => return None,
        }
        Some(())
    }
    let mut keys = Vec::new();
    for predicate in conditions {
        let Predicate::Compare {
            left,
            right,
            operator,
            ..
        } = predicate
        else {
            continue;
        };
        if access::key_comparison(*operator) != Some(query::Comparison::Eq) {
            continue;
        }
        let (a, b) = (left.sql_type()?, right.sql_type()?);
        if !(a.is_signed_integer() && b.is_signed_integer()
            || a == b && matches!(a.oid(), sql_types::Oid::TEXT | sql_types::Oid::VARCHAR))
        {
            continue;
        }
        let (mut x, mut y) = (Vec::new(), Vec::new());
        if columns(left, &mut x).is_none()
            || columns(right, &mut y).is_none()
            || x.is_empty()
            || y.is_empty()
        {
            continue;
        }
        if x[0].relation.0 >= split {
            std::mem::swap(&mut x, &mut y);
        }
        if x.iter()
            .any(|v| v.relation.0 < base || v.relation.0 >= split)
            || y.iter().any(|v| v.relation.0 < split)
        {
            continue;
        }
        if x.len() > 1 || y.len() > 1 {
            return Some(MergeKeys::Using { left: x, right: y });
        }
        keys.push((x.remove(0), y.remove(0)));
    }
    (!keys.is_empty()).then_some(MergeKeys::Pairs(keys))
}

/// A strict comparison rejects null keys. Another column can witness a
/// match only if it is required on reads and has not been null-extended.
#[derive(Clone,Copy)]
pub struct Unmatched {
    pub key:u64,
    pub index:Option<sql_types::Oid>,
}
pub(in crate::physical_planner) fn unmatched<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    demand: Demand<'_>,
    candidate: Candidate,
) -> Result<Option<Unmatched>, C::Error> {
    use LogicalOperator::*;
    let Join {
        right,
        kind: JoinKind::Left,
        conditions,
        on_probes,
        ..
    } = node
    else {
        return Ok(None);
    };
    if candidate.base != 0
        || candidate.split != 1
        || demand.prefix
        || demand.startup
        || demand.correlated
        || !catalog.join_methods().hash
        || !on_probes.is_empty()
    {
        return Ok(None);
    }
    let [
        Predicate::NullTest {
            row_width: None,
            operand: Expr::Column(ColumnRef::Column(var)),
            negated: false,
        },
    ] = demand.filters
    else {
        return Ok(None);
    };
    let [test] = conditions.as_slice() else {
        return Ok(None);
    };
    let mut first = right.as_ref();
    let mut nullable = false;
    while let Join { left, kind, .. } = first {
        nullable |= matches!(kind, JoinKind::Right | JoinKind::Full);
        first = left;
    }
    let Scan {
        table, relation, ..
    } = first
    else {
        return Ok(None);
    };
    if var.relation != *relation {
        return Ok(None);
    }
    let Some((outer, key)) = access::hash_equality(test, *relation) else {
        return Ok(None);
    };
    if !outer.column_type.sql_type.is_signed_integer() {
        return Ok(None);
    }
    let Some(witness) = var.catalog_id() else {
        return Ok(None);
    };
    if witness.0 != key {
        if nullable {return Ok(None)}
        catalog.prepare_access(table,&[])?;
        if !catalog.required_column(table,witness.0)? {return Ok(None)}
    }
    let index=super::super::scan::choose::covering::key(catalog,right,key)?;
    Ok(Some(Unmatched{key,index}))
}

pub struct Field {
    pub relation: query::RelationIndex,
    pub column: query::OutputOrdinal,
    pub field: usize,
    pub data_type: sql_types::Oid,
}

/// Only direct integer fields in a record result can use record hashing.
pub(in crate::physical_planner) fn record<C: Statistics>(
    catalog: &C,
    node: &LogicalOperator<'_>,
    candidate: Candidate,
) -> Option<JoinStrategy> {
    use LogicalOperator::*;
    let Join {
        right,
        kind: JoinKind::Inner | JoinKind::Left | JoinKind::Anti,
        conditions,
        ..
    } = node
    else {
        return None;
    };
    if !catalog.join_methods().hash || !matches!(right.as_ref(), Inline { lateral: false, .. }) {
        return None;
    }
    let Predicate::Compare {
        operator,
        left,
        right,
        ..
    } = conditions.first()?
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(query::Comparison::Eq) {
        return None;
    }
    let field = |expr: &Expr| {
        let Expr::Call {
            function: query::Function::Field(index),
            operands,
            return_type,
            ..
        } = expr
        else {
            return None;
        };
        let [Expr::Column(ColumnRef::Column(var))] = operands.as_ref() else {
            return None;
        };
        let query::ColumnIdentity::Output(column) = var.identity else {
            return None;
        };
        let (_, data_type) = var.column_type.sql_type.record_fields()?.get(*index)?;
        if data_type != return_type || !data_type.is_signed_integer() {
            return None;
        }
        Some(Field {
            relation: var.relation,
            column,
            field: *index,
            data_type: data_type.oid(),
        })
    };
    let (mut outer, mut inner) = (field(left)?, field(right)?);
    if outer.relation.0 == candidate.split {
        std::mem::swap(&mut outer, &mut inner);
    }
    (inner.relation.0 == candidate.split
        && outer.relation.0 >= candidate.base
        && outer.relation.0 < candidate.split)
        .then_some(JoinStrategy::Record { outer, inner })
}
