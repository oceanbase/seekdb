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
use physical_plan::OperatorKind;
use super::{access, PlanCatalog, ProjectionSpec, ScanTable};
use physical_plan::{IndexEndpoint, IndexSearch, ScanAccess};
use query::{ColumnRef, Comparison, Expr, Predicate};
use sql_types::postgres::builtins::procedure;

// GROUP BY () produces one group even over an empty input, just like
// an ungrouped aggregate. Repeated empty sets must retain their duplicates.
fn one_group(spec: &ProjectionSpec<'_>) -> bool {
    spec.group_keys.is_empty()
        && (spec.group_sets.is_empty() || matches!(spec.group_sets.as_slice(), [set] if set.is_empty()))
}

fn extremum(spec: &ProjectionSpec<'_>) -> Option<(u64, bool)> {
    if !one_group(spec)
        || !spec.having.is_empty()
        || spec.lock.is_some()
        || spec.distinct_on != 0
    {
        return None;
    }
    let [target, rest @ ..] = spec.projection.as_slice() else {
        return None;
    };
    fn independent(e: &Expr, agg: &Expr) -> bool {
        if e == agg {
            return true;
        }
        !matches!(
            e,
            Expr::Column(_)
                | Expr::Aggregate(_)
                | Expr::Window(_)
                | Expr::Subquery { .. }
                | Expr::Quantified { .. }
        ) && !e.any_child(|v| !independent(v, agg))
    }
    if !spec
        .order
        .iter()
        .all(|key| independent(&key.expression, &target.expression))
        || !rest
            .iter()
            .all(|item| independent(&item.expression, &target.expression))
    {
        return None;
    }
    target_key(spec, &target.expression)
}

fn target_key(spec: &ProjectionSpec<'_>, expr: &Expr) -> Option<(u64, bool)> {
    let Expr::Aggregate(agg) = expr else {
        return None;
    };
    if agg.filter.is_some() || !agg.order.is_empty() {
        return None;
    }
    let [Expr::Column(ColumnRef::Column(var))] = agg.arguments.as_slice() else {
        return None;
    };
    if !var.column_type.sql_type.is_signed_integer() {
        return None;
    }
    let id = var.catalog_id()?.0;
    let def = spec.definitions.get(&agg.function?.oid)?;
    if !def.transition_strict
        || def.initial_value.is_some()
        || def.final_function != sql_types::Oid::INVALID
    {
        return None;
    }
    let reverse = procedure::extremum(def.transition)?;
    Some((id, reverse))
}

/// Each extremum owns a separate scalar probe. A global Limit above
/// the ordered leaf streams selects the best non-NULL candidate, including
/// when some (or all) of the selected leaves are empty.
pub(super) fn inherited<'sql, C: PlanCatalog>(
    spec: &mut ProjectionSpec<'sql>, input: &ScanTable<C::Table>, catalog: &C,
) -> Result<Option<super::PlannedBlock<'sql, C::Table, C::Index>>, C::Error> {
    use physical_plan::{Operator as Node, ScalarProbe, ProbeKind, SortKey};
    use sql_types::{ColumnDesc, RowLayout};
    if !input.ordinary || !catalog.index_scans_enabled() || !spec.filter.is_empty()
        || !one_group(spec) || !spec.having.is_empty()
        || spec.distinct_on != 0 || spec.lock.is_some() || spec.requested_order != 0
        || spec.projection.is_empty() {
        return Ok(None);
    }
    let mut probes = Vec::new();
    let mut replacements = Vec::new();
    for item in &spec.projection {
        let Some((id, reverse)) = target_key(spec, &item.expression) else { return Ok(None) };
        let Some(ty) = item.sql_type.clone() else { return Ok(None) };
        let paths = catalog.extremum_leaves(&input.handle, id)?;
        if paths.len() < 2 { return Ok(None); }
        let leaves = paths.into_iter().map(|path| {
            let bounds = IndexEndpoint {
                prefix: vec![], lower: i64::MIN, upper: i64::MAX, parameter: None, reverse,
                descending: path.descending, nulls_first: path.nulls_first,
            };
            Node::draft(OperatorKind::Scan {
                table: path.table,
                access: ScanAccess::Secondary { index: path.index, key: IndexSearch::Endpoint(bounds) },
            })
        }).collect();
        let key = SortKey {
            comparison: sql_types::query::SortComparison::Default, slot: physical_expr::InputSlot(0),
            descending: reverse, nulls_first: false,
        };
        let layout = std::sync::Arc::new(RowLayout::new(vec![ColumnDesc::new(ty.clone(), true)]));
        let merge = super::ordered_union::merge(leaves, key, &layout);
        replacements.push(Expr::Subquery {
            index: probes.len(), width: 1, return_type: Some(ty), nullable: true,
            display_width: Default::default(), kind: query::SubqueryKind::Scalar,
        });
        probes.push(ScalarProbe {
            input: Node::draft(OperatorKind::Limit { input: Box::new(merge), count: 1, offset: 0 }),
            kind: ProbeKind::Scalar(physical_plan::ScalarOutput::MinMax), scope: physical_plan::ProbeScope::Statement,
        });
    }
    let mut spec = std::mem::take(spec);
    spec.group_sets.clear();
    let bindings = super::PhysicalExprBuilder::new(&[]).with_scalars(probes.len());
    let root = Node::draft(OperatorKind::ScalarApply { outer: Box::new(Node::draft(OperatorKind::OneRow)), probes });
    let mut originals = Vec::new();
    for (target, replacement) in spec.projection.iter_mut().zip(replacements) {
        for key in &mut spec.order {
            if key.expression == target.expression { key.expression = replacement.clone(); }
        }
        originals.push(std::mem::replace(&mut target.expression, replacement));
    }
    spec.hash_distinct = false;
    let mut plan = super::builder::project_query(spec, bindings, root, Default::default())?;
    for (item, expr) in plan.output_columns.iter_mut().zip(originals) {
        item.expression = expr;
    }
    Ok(Some(plan))
}

fn bounds(spec: &ProjectionSpec<'_>) -> Option<(Vec<u64>, IndexEndpoint)> {
    let (id, reverse) = extremum(spec)?;
    let mut keys = vec![];
    let mut endpoint = IndexEndpoint {
        lower: i64::MIN, upper: i64::MAX, prefix: vec![], parameter: None, reverse, descending: false, nulls_first: false,
    };
    for p in &spec.filter {
        let Predicate::Compare {
            operator,
            left: Expr::Column(ColumnRef::Column(field)),
            right: Expr::SignedInteger { value, .. },
            ..
        } = p
        else {
            return None;
        };
        if !field.column_type.sql_type.is_signed_integer() {
            return None;
        }
        let column = field.catalog_id()?.0;
        let op = access::key_comparison(*operator)?;
        if column != id {
            if op != Comparison::Eq || keys.contains(&column) {
                return None;
            }
            keys.push(column);
            endpoint.prefix.push(*value);
        } else if !endpoint.restrict(op, *value) {
            return None;
        }
    }
    keys.push(id);
    Some((keys, endpoint))
}

/// An outer equality also proves that every matching row has the same
/// non-null key, so a filtered heap scan can stop at its first match.
pub(super) fn correlated<'sql, C: PlanCatalog>(
    spec: &mut ProjectionSpec<'sql>, root: &mut super::Operator<C::Table, C::Index>,
    bindings: &mut super::PhysicalExprBuilder<'_>, width: usize, catalog: &C,
) -> Result<Option<super::PlannedBlock<'sql, C::Table, C::Index>>, C::Error> {
    use physical_plan::{Operator as Node, Projection, ProjectionItem};
    let Some((id, reverse)) = extremum(spec) else { return Ok(None) };
    let Node { kind: OperatorKind::BindOuter { input }, .. } = root else { return Ok(None) };
    let Some(table) = super::shape::full_scan(input) else { return Ok(None) };
    let [predicate @ Predicate::Compare { operator, left, right, .. }] = spec.filter.as_slice() else {
        return Ok(None);
    };
    // A commuted equality has the same non-null extremum, with the
    // parameter on the left and the local indexed attribute on the right.
    let (left, right) = if matches!(left, Expr::OuterColumn { .. })
        && access::key_comparison(*operator) == Some(Comparison::Eq) {
        (right, left)
    } else { (left, right) };
    let Expr::Column(ColumnRef::Column(field)) = left else { return Ok(None) };
    if field.catalog_id().map(|v| v.0) != Some(id) || !matches!(right, Expr::OuterColumn { .. })
        || !right.sql_type().is_some_and(|ty| ty.is_signed_integer()) {
        return Ok(None);
    }
    let Some(op @ (Comparison::Eq | Comparison::Lt | Comparison::Le | Comparison::Gt | Comparison::Ge))
        = access::key_comparison(*operator) else { return Ok(None) };
    let Some(slot) = bindings.expression(right)?.input_slot().filter(|s| s.0 < width) else { return Ok(None) };
    let covering = if catalog.index_scans_enabled() {
        catalog.covering_index(table, &[id], &[id])?.filter(|p| !p.fetch_heap && p.positions.as_slice() == [0])
    } else { None };
    let scan = if let Some(path) = covering {
        let Node { kind: OperatorKind::Scan { table, .. }, .. } = *std::mem::replace(input, Box::new(Node::draft(OperatorKind::OneRow))) else { unreachable!() };
        let bounds = IndexEndpoint {
            prefix: vec![], lower: i64::MIN, upper: i64::MAX, reverse, parameter: Some((slot, op)),
            descending: false, nulls_first: false,
        };
        Node::draft(OperatorKind::Scan { table, access: ScanAccess::Secondary { index: path.storage, key: IndexSearch::Endpoint(bounds) } })
    } else if op == Comparison::Eq {
        let Some(output) = bindings.expression(left)?.input_slot() else { return Ok(None) };
        let nonnull = Predicate::NullTest { row_width: None, operand: left.clone(), negated: true };
        let predicates = vec![bindings.predicate(&nonnull)?, bindings.predicate(predicate)?];
        let input = Box::new(std::mem::replace(root, Node::draft(OperatorKind::OneRow)));
        Node::draft(OperatorKind::Projection {
            input: Box::new(Node::draft(OperatorKind::Filter { input, predicates: physical_expr::ExpressionGroup::predicates(predicates)})),
            expressions: Projection::from_items(vec![ProjectionItem::Forward(output)], 0),
        })
    } else {
        return Ok(None);
    };
    Ok(Some(project(std::mem::take(spec), scan, catalog.hash_aggregation_enabled())?))
}

pub(super) fn choose<C: PlanCatalog>(
    spec: &ProjectionSpec<'_>,
    input: &ScanTable<C::Table>,
    catalog: &C,
) -> Result<Option<ScanAccess<C::Index>>, C::Error> {
    if !catalog.index_scans_enabled() || !input.ordinary {
        return Ok(None);
    }
    let Some((keys, bounds)) = bounds(spec) else {
        return Ok(None);
    };
    let Some(path) = catalog.covering_index(&input.handle, &keys, &keys)? else {
        return Ok(None);
    };
    if path.fetch_heap || !path.positions.iter().copied().eq(0..keys.len()) {
        return Ok(None);
    }
    Ok(Some(ScanAccess::Secondary {
        index: path.storage,
        key: IndexSearch::Endpoint(bounds),
    }))
}

/// Rebind repeated occurrences of the same aggregate to the scalar result.
/// Keep sorting, DISTINCT and set expansion outside the one-row subquery.
pub(super) fn project<'a, T, I>(
    mut spec: ProjectionSpec<'a>,
    scan: super::Operator<T, I>,
    hash: bool,
) -> Result<super::PlannedBlock<'a, T, I>, super::PlanBuildError> {
    use super::{builder, PhysicalExprBuilder, PlanBuildError};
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
    spec.group_sets.clear();
    let hashed = hash && spec.distinct && spec.requested_order == 0 && spec.projection.len() == 1;
    spec.hash_distinct = hashed;
    let root = Node::draft(OperatorKind::ScalarSubquery {
        replaces_minmax: true,
        result_type,
        input: Box::new(Node::draft(OperatorKind::Limit {
            input: Box::new(scan),
            offset: 0,
            count: 1,
        })),
    });
    let mut plan = builder::project_query(spec, PhysicalExprBuilder::new(&[id]), root, Default::default())?;
    if hashed {
        if let Node { kind: OperatorKind::Aggregate { hashed, sets, .. }, .. } = &mut plan.plan.root {
            *hashed = true;
            sets.clear();
        }
    }
    for (item, expr) in plan.output_columns.iter_mut().zip(originals) {
        item.expression = expr;
    }
    Ok(plan)
}

/// For a constant argument, a single qualifying row establishes the result.
/// A known NULL fails the IS NOT NULL test before the scan is opened.
pub(super) fn constant(spec: &ProjectionSpec<'_>) -> Option<values::ScalarValue> {
    let [item] = spec.projection.as_slice() else {
        return None;
    };
    if !one_group(spec)
        || !spec.having.is_empty()
        || spec.lock.is_some()
        || !spec.order.is_empty()
        || spec.distinct
        || !spec.filter.is_empty()
    {
        return None;
    }
    let Expr::Aggregate(agg) = &item.expression else {
        return None;
    };
    let [arg] = &agg.arguments[..] else {
        return None;
    };
    if agg.filter.is_some()
        || !agg.order.is_empty()
        || !arg.is_immutable()
        || arg.depends_on_row()
        || arg.uses_parameter()
        || arg.contains_set_returning_call()
    {
        return None;
    }
    let def = spec.definitions.get(&agg.function?.oid)?;
    if !def.transition_strict
        || def.initial_value.is_some()
        || def.final_function != sql_types::Oid::INVALID
    {
        return None;
    }
    procedure::extremum(def.transition)?;
    super::PhysicalExprBuilder::new(&[]).fold_constant(arg, &[])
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
    let mut input = Node::draft(OperatorKind::Scan {
        table,
        access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
    });
    if value.is_null() {
        let guard = physical_expr::PhysicalExpr::constant(
            values::ScalarValue::boolean(false),
            sql_types::Oid::BOOL.sql_type(),
        );
        input = Node::draft(OperatorKind::Filter {
            input: Box::new(input),
            predicates: physical_expr::ExpressionGroup::predicates(vec![guard]),
        });
    }
    let project = Node::draft(OperatorKind::Projection {
        input: Box::new(input),
        expressions: Projection::from_items(vec![ProjectionItem::Constant(value, column.clone())], 0),
    });
    let root = Node::draft(OperatorKind::ScalarSubquery {
        replaces_minmax: true,
        result_type: column.sql_type.clone(),
        input: Box::new(Node::draft(OperatorKind::Limit {
            input: Box::new(project),
            offset: 0,
            count: 1,
        })),
    });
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
