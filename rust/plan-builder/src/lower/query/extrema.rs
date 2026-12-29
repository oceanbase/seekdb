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

//! A scalar extremum over an ordered index needs only its first or last
//! non-null entry. Require a complete proof of every range restriction.
use super::{PlanCatalog, ProjectionSpec, ScanTable};
use physical_plan::{IndexEndpoint, IndexSearch, ScanAccess};
use query::{ColumnRef, Expr};

/// Each extremum owns a separate scalar probe. A global Limit above
/// the ordered leaf streams selects the best non-NULL candidate, including
/// when some (or all) of the selected leaves are empty.
pub(super) fn inherited<'sql, C: PlanCatalog>(
    spec: &mut ProjectionSpec<'sql>,
    input: &ScanTable<C::Table>,
    catalog: &C,
    plan: Vec<(bool, Vec<optimizer::physical_planner::scan::LeafIndex>)>,
) -> Result<super::PlannedBlock<'sql, C::Table, C::Index>, C::Error> {
    use physical_plan::{Operator as Node, ProbeKind, ScalarProbe, SortKey};
    use sql_types::{ColumnDesc, RowLayout};
    let mut probes = Vec::new();
    let mut replacements = Vec::new();
    if plan.len() != spec.projection.len() {
        return Err(super::Unsupported.into());
    }
    for (item, (reverse, paths)) in spec.projection.iter().zip(plan) {
        let ty = item.sql_type.clone().ok_or(super::Unsupported)?;
        let leaves = paths
            .into_iter()
            .map(|path| {
                let bounds = IndexEndpoint {
                    prefix: vec![],
                    lower: i64::MIN,
                    upper: i64::MAX,
                    parameter: None,
                    reverse,
                    descending: path.descending,
                    nulls_first: path.nulls_first,
                };
                let table = catalog.bind_leaf(&input.handle, path.position)?;
                let index = catalog.bind_index(&table, path.index)?;
                Ok(Node::Scan {
                    table,
                    access: ScanAccess::Secondary {
                        index,
                        key: IndexSearch::Endpoint(bounds),
                    },
                })
            })
            .collect::<Result<Vec<_>, C::Error>>()?;
        let key = SortKey {
            comparison: sql_types::query::SortComparison::Default,
            slot: physical_expr::InputSlot(0),
            descending: reverse,
            nulls_first: false,
        };
        let layout = std::sync::Arc::new(RowLayout::new(vec![ColumnDesc::new(ty.clone(), true)]));
        let merge = super::ordered_union::merge(leaves, key, &layout);
        replacements.push(Expr::Subquery {
            index: probes.len(),
            width: 1,
            return_type: Some(ty),
            nullable: true,
            display_width: Default::default(),
            kind: query::SubqueryKind::Scalar,
        });
        probes.push(ScalarProbe {
            input: Node::Limit {
                input: Box::new(merge),
                count: 1,
                offset: 0,
            },
            kind: ProbeKind::Scalar(physical_plan::ScalarOutput::MinMax),
            scope: physical_plan::ProbeScope::Statement,
        });
    }
    let mut spec = std::mem::take(spec);
    let bindings = super::PhysicalExprBuilder::new(&[]).with_scalars(probes.len());
    let root = Node::ScalarApply {
        outer: Box::new(Node::OneRow),
        probes,
    };
    let mut originals = Vec::new();
    for (target, replacement) in spec.projection.iter_mut().zip(replacements) {
        for key in &mut spec.order {
            if key.expression == target.expression {
                key.expression = replacement.clone();
            }
        }
        originals.push(std::mem::replace(&mut target.expression, replacement));
    }
    spec.hash_distinct = false;
    let mut plan = super::builder::project_query(spec, bindings, root, Default::default())?;
    for (item, expr) in plan.output_columns.iter_mut().zip(originals) {
        item.expression = expr;
    }
    Ok(plan)
}

/// Rebind repeated occurrences of the same aggregate to the scalar result.
/// Keep sorting, DISTINCT and set expansion outside the one-row subquery.
pub(super) fn project<'a, T, I>(
    mut spec: ProjectionSpec<'a>,
    scan: super::Operator<T, I>,
    hash: bool,
) -> Result<super::PlannedBlock<'a, T, I>, super::PlanBuildError> {
    use super::{PhysicalExprBuilder, PlanBuildError, builder};
    use physical_plan::Operator as Node;
    fn replace(e: &mut Expr, agg: &Expr, var: &Expr) {
        if e == agg {
            *e = var.clone();
        } else {
            e.for_each_child_mut(|child| replace(child, agg, var));
        }
    }
    let original = spec.projection[0].expression.clone();
    let Expr::Aggregate(agg) = &original else {
        return Err(PlanBuildError::Unsupported);
    };
    let [Expr::Column(ColumnRef::Column(column))] = agg.arguments.as_slice() else {
        return Err(PlanBuildError::Unsupported);
    };
    let id = column.catalog_id().ok_or(PlanBuildError::Unsupported)?.0;
    let mut column = column.clone();
    column.column_type.nullable = true;
    let result_type = column.column_type.sql_type.clone();
    let var = Expr::Column(ColumnRef::Column(column));
    let mut originals = vec![];
    for target in &mut spec.projection {
        originals.push(target.expression.clone());
        replace(&mut target.expression, &original, &var);
    }
    for key in &mut spec.order {
        replace(&mut key.expression, &original, &var);
    }
    spec.filter.clear();
    let hashed = hash && spec.distinct && spec.requested_order == 0 && spec.projection.len() == 1;
    spec.hash_distinct = hashed;
    let root = Node::ScalarSubquery {
        replaces_minmax: true,
        result_type,
        input: Box::new(Node::Limit {
            input: Box::new(scan),
            offset: 0,
            count: 1,
        }),
    };
    let mut plan = builder::project_query(
        spec,
        PhysicalExprBuilder::new(&[id]),
        root,
        Default::default(),
    )?;
    if hashed {
        if let Node::Aggregate { hashed, sets, .. } = &mut plan.plan.root {
            *hashed = true;
            sets.clear();
        }
    }
    for (item, expr) in plan.output_columns.iter_mut().zip(originals) {
        item.expression = expr;
    }
    Ok(plan)
}

pub(super) fn first_row<'a, T, I>(
    spec: ProjectionSpec<'a>,
    table: T,
    value: values::ScalarValue,
) -> Result<super::PlannedBlock<'a, T, I>, super::PlanBuildError> {
    use physical_plan::{
        Operator as Node, PhysicalPlan, PrimaryKeySelection, PrimaryScan, Projection,
        ProjectionItem,
    };
    let column = super::builder::output_column(&spec.projection[0].expression)?;
    let mut input = Node::Scan {
        table,
        access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
    };
    if value.is_null() {
        let guard = physical_expr::PhysicalExpr::constant(
            values::ScalarValue::boolean(false),
            sql_types::Oid::BOOL.sql_type(),
        );
        input = Node::Filter {
            input: Box::new(input),
            predicates: physical_expr::ExpressionGroup::predicates(vec![guard]),
        };
    }
    let project = Node::Projection {
        input: Box::new(input),
        expressions: Projection::from_items(vec![ProjectionItem::Constant(value)], 0),
    };
    let root = Node::ScalarSubquery {
        replaces_minmax: true,
        result_type: column.sql_type.clone(),
        input: Box::new(Node::Limit {
            input: Box::new(project),
            offset: 0,
            count: 1,
        }),
    };
    Ok(super::PlannedBlock {
        hidden_order: None,
        plan: PhysicalPlan {
            root,
            output: sql_types::RowLayout::new(vec![column]),
        },
        output_columns: spec.projection,
        parameter_types: Default::default(),
    })
}
