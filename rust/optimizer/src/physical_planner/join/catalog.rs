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

//! Restrict a catalog RIGHT join with a strict driver-name equality.
//! Both access methods are necessary. Keep the WHERE and ON expressions
//! intact for recheck and identify the driver by its logical column.
use crate::{LogicalOperator, ScanBinding, Statistics};
use query::{
    ColumnIdentity, ColumnRef, ComparisonOperator, Expr, Function, JoinKind, Predicate, Var,
};
use sql_types::{Oid, postgres::builtins::procedure};
use values::ScalarValue;

pub enum CatalogKey {
    NamePrefix,
    PackedColumn,
}

pub struct CatalogJoin {
    pub name_index: Oid,
    pub column_index: Oid,
    pub name: ScalarValue,
    pub name_predicate: usize,
    pub driver: Var,
    pub suffix: i16,
}

fn column(expr: &Expr) -> Option<&Var> {
    let Expr::Column(ColumnRef::Column(var)) = expr else {
        return None;
    };
    Some(var)
}

fn argument(expr: &Expr) -> Option<&Var> {
    match expr {
        Expr::Call {
            function: Function::DomainCast(oid, _),
            operands,
            ..
        } if *oid < Oid::FIRST_USER => {
            let [value] = operands.as_ref() else {
                return None;
            };
            if expr.sql_type()?.base_type() != &value.sql_type()? {
                return None;
            }
            column(value)
        }
        _ => column(expr),
    }
}

fn source<'a, 'sql>(
    node: &'a LogicalOperator<'sql>,
    key: &Var,
) -> Option<(&'a ScanBinding<'sql>, u64)> {
    match node {
        LogicalOperator::Scan {
            table, lock: None, ..
        } if table.id < Oid::FIRST_USER
            && table.sampling.is_none()
            && table.index_hints.is_none() =>
        {
            Some((table, key.catalog_id()?.0))
        }
        LogicalOperator::Inline {
            input,
            lateral: false,
            common_table: false,
            view: None,
            ..
        } => {
            let LogicalOperator::Project { input, columns, .. } = input.as_ref() else {
                return None;
            };
            let ColumnIdentity::Output(index) = key.identity else {
                return None;
            };
            if columns
                .iter()
                .any(|column| argument(&column.expression).is_none())
            {
                return None;
            };
            source(input, argument(&columns.get(index.0)?.expression)?)
        }
        _ => None,
    }
}
fn equality(predicate: &Predicate) -> Option<(Oid, &Expr, &Expr)> {
    let Predicate::Compare {
        operator,
        left,
        right,
        ..
    } = predicate
    else {
        return None;
    };
    let procedure = match operator {
        ComparisonOperator::Catalog(routine) => routine.oid,
        ComparisonOperator::NamedComparison { procedure, .. } => *procedure,
        _ => return None,
    };
    Some((procedure, left, right))
}
fn constant<'a>(
    predicate: &'a Predicate,
    procedures: &[Oid],
    relation: usize,
    evaluator: &dyn crate::ExpressionEvaluator,
) -> Option<(&'a Var, ScalarValue)> {
    let (operator, left, right) = equality(predicate)?;
    if !procedures.contains(&operator) {
        return None;
    }
    let (column, value) = match (column(left), column(right)) {
        (Some(key), None) => (key, right),
        (None, Some(key)) => (key, left),
        _ => return None,
    };
    if column.relation.0 != relation || !value.is_immutable() || value.depends_on_row() {
        return None;
    }
    let value = evaluator.constant_value(value)?;
    (!value.is_null()).then_some((column, value))
}
pub(crate) fn select<C: Statistics>(
    catalog: &mut C,
    root: &LogicalOperator<'_>,
) -> Result<Option<CatalogJoin>, C::Error> {
    use LogicalOperator::*;
    let Project { input, .. } = root else {
        return Ok(None);
    };
    let Filter { input, predicates } = input.as_ref() else {
        return Ok(None);
    };
    let Join {
        left,
        right,
        kind: JoinKind::Right,
        conditions,
        on_probes,
        lock: None,
        ..
    } = input.as_ref()
    else {
        return Ok(None);
    };
    let Scan {
        table, lock: None, ..
    } = right.as_ref()
    else {
        return Ok(None);
    };
    if table.id >= Oid::FIRST_USER
        || !on_probes.is_empty()
        || !catalog.index_scans_enabled()
        || !catalog.join_methods().nested_loop
    {
        return Ok(None);
    }
    let [condition] = conditions.as_slice() else {
        return Ok(None);
    };
    let Some((procedure::OIDEQ, x, y)) = equality(condition) else {
        return Ok(None);
    };
    let (Some(a), Some(b)) = (column(x), column(y)) else {
        return Ok(None);
    };
    let (driver, inner) = match (a.relation.0, b.relation.0) {
        (0, 1) => (a, b),
        (1, 0) => (b, a),
        _ => return Ok(None),
    };
    let Some((name_predicate, (key, name))) = predicates
        .iter()
        .enumerate()
        .find_map(|(pos, p)| {
            constant(p, &[procedure::NAMEEQ], 0, catalog.evaluator()).map(|test| (pos, test))
        })
    else {
        return Ok(None);
    };
    let Some((outer, id)) = source(left, key) else {
        return Ok(None);
    };
    let Some((second, value)) = predicates.iter().find_map(|p| {
        constant(
            p,
            &[procedure::INT2EQ, procedure::INT24EQ, procedure::INT42EQ],
            1,
            catalog.evaluator(),
        )
    }) else {
        return Ok(None);
    };
    let (Some(first), Some(second), Some(suffix)) = (
        inner.catalog_id(),
        second.catalog_id(),
        value
            .as_i64()
            .ok()
            .flatten()
            .and_then(|v| i16::try_from(v).ok()),
    ) else {
        return Ok(None);
    };
    if matches!(left.as_ref(), Scan { .. }) {
        catalog.prepare_access(outer, &[])?;
    }
    catalog.prepare_access(table, &[])?;
    let Some(name_index) = catalog.catalog_access(outer, CatalogKey::NamePrefix, &[id])? else {
        return Ok(None);
    };
    let Some(column_index) =
        catalog.catalog_access(table, CatalogKey::PackedColumn, &[first.0, second.0])?
    else {
        return Ok(None);
    };
    Ok(Some(CatalogJoin {
        name_index,
        column_index,
        name,
        name_predicate,
        driver: driver.clone(),
        suffix,
    }))
}
