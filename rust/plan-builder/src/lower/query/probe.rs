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

//! Bind the outer column expressions and index identities selected for a probe.

use super::{Operator, PhysicalExprBuilder, PlanCatalog, ProjectionSpec, Unsupported};
use optimizer::physical_planner::probe::Endpoint;
use physical_plan::{IndexSearch, Projection, ProjectionItem, ScanAccess};
use query::{Expr, Predicate};

pub(super) fn array<C: PlanCatalog>(
    catalog: &C,
    root: &mut Operator<C::Table, C::Index>,
    bindings: &mut PhysicalExprBuilder<'_>,
    width: usize,
    index: sql_types::Oid,
    outer: Option<Box<Expr>>,
) -> Result<(), C::Error> {
    let Operator::BindOuter { input } = root else {
        return Err(Unsupported.into());
    };
    let Operator::Scan { table, access } = input.as_mut() else {
        return Err(Unsupported.into());
    };
    let key = match outer {
        Some(expr) => {
            let slot = bindings
                .expression(&expr)?
                .input_slot()
                .filter(|slot| slot.0 < width)
                .ok_or(Unsupported)?;
            IndexSearch::Outer {
                slot,
                position: 0,
                covered: true,
            }
        }
        None => IndexSearch::Tuple(values::TupleSearch {
            heap: Some(values::HeapFetch::Member {
                position: 0,
                covered: true,
            }),
            bound: Vec::new(),
            comparison: query::Comparison::Eq,
            bitmap: false,
        }),
    };
    *access = ScanAccess::Secondary {
        index: catalog.bind_index(table, index)?,
        key,
    };
    Ok(())
}

pub(super) fn extremum<'sql, C: PlanCatalog>(
    catalog: &C,
    mut spec: ProjectionSpec<'sql>,
    root: Operator<C::Table, C::Index>,
    bindings: &mut PhysicalExprBuilder<'_>,
    width: usize,
    endpoint: Endpoint,
    hash: bool,
) -> Result<super::PlannedBlock<'sql, C::Table, C::Index>, C::Error> {
    let scan = match endpoint {
        Endpoint::Index { index, bounds } => {
            let Operator::BindOuter { input } = root else {
                return Err(Unsupported.into());
            };
            let Operator::Scan { table, .. } = *input else {
                return Err(Unsupported.into());
            };
            let bounds = bounds.bind(|outer| {
                bindings
                    .expression(&outer)?
                    .input_slot()
                    .filter(|slot| slot.0 < width)
                    .ok_or(super::PlanBuildError::Unsupported)
            })?;
            let access = ScanAccess::Secondary {
                index: catalog.bind_index(&table, index)?,
                key: IndexSearch::Endpoint(bounds),
            };
            Operator::Scan { table, access }
        }
        Endpoint::First { column } => {
            let output = bindings
                .expression(&column)?
                .input_slot()
                .ok_or(Unsupported)?;
            let nonnull = Predicate::NullTest {
                row_width: None,
                operand: column,
                negated: true,
            };
            let [predicate] = spec.filter.as_slice() else {
                return Err(Unsupported.into());
            };
            let predicates = vec![
                bindings.predicate(&nonnull)?,
                bindings.predicate(predicate)?,
            ];
            Operator::Projection {
                input: Box::new(Operator::Filter {
                    input: Box::new(root),
                    predicates: physical_expr::ExpressionGroup::predicates(predicates),
                }),
                expressions: Projection::from_items(vec![ProjectionItem::Forward(output)], 0),
            }
        }
    };
    spec.filter.clear();
    Ok(super::extrema::project(spec, scan, hash)?)
}

pub(super) fn lookup(
    builder: &mut PhysicalExprBuilder<'_>,
    key: &Expr,
    column: &Expr,
    target: &Expr,
    width: usize,
    first_only: bool,
) -> Result<physical_plan::ProbeKind, super::PlanBuildError> {
    use super::PlanBuildError;
    let local =
        |slot: physical_expr::InputSlot| slot.0.checked_sub(width).map(physical_expr::InputSlot);
    let inner = builder
        .expression(column)?
        .input_slot()
        .and_then(local)
        .ok_or(PlanBuildError::Unsupported)?;
    let output = builder
        .expression(target)?
        .input_slot()
        .and_then(local)
        .ok_or(PlanBuildError::Unsupported)?;
    let key = builder.expression(key)?;
    let mut outside = true;
    key.visit_inputs(&mut |slot| outside &= slot.0 < width);
    if !outside {
        return Err(PlanBuildError::Unsupported);
    }
    Ok(physical_plan::ProbeKind::IntegerLookup {
        key,
        inner,
        output,
        first_only,
    })
}
