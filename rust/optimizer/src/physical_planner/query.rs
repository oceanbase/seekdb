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

//! Build a physical tree with the statement's authorized storage handles.

use physical_plan::OperatorKind;
use super::shape;
mod product;
mod series_order;
mod empty_project_set;
mod dimensions;
pub use dimensions::order_scan_filters;
use dimensions::LoopQuals;
mod join_limit;
mod point_join;
mod expression_probe;
mod probe_chain;
mod single_row;
mod derived_probe;
mod or_join;
mod movable;
mod lookup_order;
mod foreign_join;
mod partition_pairs;
mod indexed_branch;
mod multiplicity;
mod reduce;
pub use reduce::contradiction;
mod retained_group;
mod set_cost;
mod scan_cost;
mod covering;
mod ordered_union;
mod window;
mod record_join;
mod coalesced;
mod full_keys;
mod full_constant;
mod window_join;
mod extrema;
mod exists;
mod anti;
mod right_anti;
mod joined_membership;
mod nullable_any;
mod branch_membership;
mod lateral_join;
mod unique_pairs;
mod bounded_join;
mod bitmap_join;
mod values_join;
mod lateral_membership;
mod computed_semi;
mod scalar_join;
mod fixed_exists;
mod correlated_semi;
mod parameterized;
mod materialize;
mod memoize;
mod parallel;
mod partition;
mod grouping;
mod eager_aggregate;
mod merge_group;
mod sorted_inputs;

use query::{RelationRef, FulltextMatch, RelationIndex};
use catalog_types::name_matches;
use crate::{LogicalPlan, Unsupported};
use physical_plan::{
    LockPolicy, LockSource, Inner, IndexProbe, Operator, PrimaryKeySelection, PrimaryScan, ScanAccess,
};
use physical_expr::InputSlot;

use super::access::{self, AccessStrategy, IndexPolicy};
use super::builder::{self, LockInput, PlannedBlock, PhysicalExprBuilder, PlanBuildError, ProjectionSpec};

use super::catalog::{
    ColumnOrigin, ColumnOrigins, JoinMethods, JoinPartition, OrderedIndex,
    ParallelScan, PlanCatalog, ScanTable,
};

// Move the existing subtree under the filter. Neither the input nor its
// predicates need to be cloned when a rewrite inserts a new parent.
fn wrap_filter<T, I>(
    node: &mut Operator<T, I>,
    predicates: Vec<std::sync::Arc<physical_expr::PhysicalExpr>>,
) {
    let input = Box::new(std::mem::replace(node, Operator::draft(OperatorKind::OneRow)));
    *node = Operator::draft(OperatorKind::Filter { input, predicates: physical_expr::ExpressionGroup::predicates(predicates)});
}

type PlannedQuery<'sql, T, I> = (PlannedBlock<'sql, T, I>, ColumnOrigins);
struct Input<T, I> {
    columns: Vec<catalog_types::Column>,
    source: Inner<T, I>,
    slots: Vec<u64>,
    origin: ColumnOrigin,
}

impl<T, I> Input<T, I> {
    fn append_columns(&self, output: &mut Vec<sql_types::ColumnDesc>) -> Result<(), Unsupported> {
        match &self.source {
            Inner::Table(_) => {
                for id in &self.slots {
                    let column = self.columns.iter().find(|c| c.id == *id).ok_or(Unsupported)?;
                    output.push(column.column_type.clone());
                }
            }
            Inner::Query(plan) => output.extend_from_slice(plan.output.columns()),
        }
        Ok(())
    }
}

fn outer_node<T, I>(source: Inner<T, I>) -> Operator<T, I> {
    match source {
        Inner::Table(table) => Operator::draft(OperatorKind::Scan {
            table, access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
        }),
        Inner::Query(plan) => plan.root,
    }
}

// Keep each argument intact in the projection. ScalarApply supplies lazy
// slots so CASE and COALESCE still choose which subqueries to evaluate.
fn project_arguments<T, I>(
    functions: &mut [physical_plan::RangeFunction],
    outer: Operator<T, I>,
    probes: Vec<physical_plan::ScalarProbe<T, I>>,
) -> Result<Operator<T, I>, PlanBuildError> {
    let mut arguments = Vec::new();
    for member in functions {
        project_function(&mut member.expression, &mut arguments)?;
    }
    let columns: Vec<_> = arguments
        .iter()
        .map(|arg| sql_types::ColumnDesc {
            sql_type: arg.result_type().clone(),
            nullable: true,
        })
        .collect();
    let expressions = physical_plan::Projection::bind(arguments, &columns, 0)?;
    let input = Operator::draft(OperatorKind::ScalarApply {
        outer: Box::new(outer),
        probes,
    });
    Ok(Operator::draft(OperatorKind::Projection {
        input: Box::new(input),
        expressions,
    }))
}

fn project_function(
    function: &mut std::sync::Arc<physical_expr::PhysicalExpr>,
    slots: &mut Vec<std::sync::Arc<physical_expr::PhysicalExpr>>,
) -> Result<(), PlanBuildError> {
    use physical_expr::{PhysicalExpr, PhysicalExprKind};
    let (arguments, call) = match function.kind() {
        PhysicalExprKind::Call { function, arguments, .. }
            if function.row_function().is_some_and(|f| f.returns_set() || !f.output_fields().is_empty()) =>
                (arguments.to_vec(), function.row_function()),
        PhysicalExprKind::SessionCall { function, arguments, .. }
            if function.returns_set() || !function.output_fields().is_empty()
                || matches!(function, sql_types::postgres::routines::SessionFunction::JsonPopulate { scan: true, .. }) =>
                (arguments.clone(), Some(*function)),
        _ => (vec![function.clone()], None),
    };
    let start = slots.len();
    slots.extend(arguments);
    let slot = |i: usize| PhysicalExprKind::Input(InputSlot(start + i));
    let kind = if let Some(call) = call {
        let arguments = slots[start..]
            .iter()
            .enumerate()
            .map(|(i, field)| PhysicalExpr::try_new(slot(i), field.result_type().clone()))
            .collect::<Result<_, _>>()?;
        let fields = match function.kind() {
            PhysicalExprKind::SessionCall { fields, .. } => fields.clone(),
            _ => Box::default(),
        };
        PhysicalExprKind::SessionCall { function: call, arguments, fields }
    } else {
        slot(0)
    };
    *function = PhysicalExpr::try_new(kind, function.result_type().clone())?;
    Ok(())
}

fn leaf_input<C: PlanCatalog>(
    node: LogicalPlan<'_>,
    restrictions: &[query::Predicate],
    previous: &[Vec<u64>],
    parents: &[&[Vec<u64>]],
    catalog: &mut C,
    parameters: &mut std::collections::BTreeMap<usize, sql_types::SqlType>,
) -> Result<Input<C::Table, C::Index>, C::Error> {
    match node {
        LogicalPlan::Sample { table, block, percent, seed } => {
            let mut bindings = PhysicalExprBuilder::correlated(parents, &[]);
            let percent = bindings.expression(&percent)?;
            let seed = seed.as_ref().map(|e| bindings.expression(e)).transpose()?;
            parameters.extend(bindings.parameter_types());
            // Sample the complete relation before applying WHERE or LIMIT.
            let table = catalog.take_table(&table, &[])?;
            if !table.ordinary { return Err(Unsupported.into()); }
            catalog.require_base(&table.handle)?;
            let output = table.slots.iter().map(|id| table.columns.iter().find(|c| c.id == *id)
                .map(|c|c.column_type.clone()).ok_or(Unsupported)).collect::<Result<Vec<_>,_>>()?;
            let root = Operator::draft(OperatorKind::Sample {
                input: Box::new(outer_node(Inner::Table(table.handle))), block, percent, seed,
            });
            Ok(Input { columns: table.columns, slots: table.slots, origin: table.origin,
                source: Inner::Query(Box::new(physical_plan::PhysicalPlan {
                    root, output: sql_types::RowLayout::new(output),
                })),
            })
        }
        LogicalPlan::Scan { table, .. } if table.index_hints.is_none() => {
            let table = catalog.take_table(&table, restrictions)?;
            if !table.ordinary { return Err(Unsupported.into()); }
            catalog.require_base(&table.handle)?;
            Ok(Input { columns: table.columns, source: Inner::Table(table.handle), slots: table.slots, origin: table.origin })
        }
        // A quantified SELECT without FROM has a single candidate with
        // no input columns. Its predicate and comparison run on that row.
        LogicalPlan::OneRow => Ok(Input {
            columns: Vec::new(),
            source: Inner::Query(Box::new(physical_plan::PhysicalPlan {
                root: Operator::draft(OperatorKind::OneRow),
                output: sql_types::RowLayout::new(Vec::new()),
            })),
            slots: Vec::new(),
            origin: ColumnOrigin::default(),
        }),
        LogicalPlan::FunctionScan { argument, ordinality, probes, alias, columns } => {
            let (ids, probes): (Vec<_>, Vec<_>) = probes.into_iter().unzip();
            let mut bindings = PhysicalExprBuilder::correlated(parents, previous).with_scalar_ids(ids);
            let arguments = match &argument {
                query::Expr::Row(members) => members.as_slice(),
                value => std::slice::from_ref(value),
            };
            let mut functions = Vec::with_capacity(arguments.len());
            let mut output = Vec::new();
            for argument in arguments {
                let expression = bindings.function_scan(argument)?;
                let start = output.len();
                let fields = argument.output_fields();
                if fields.is_empty() {
                    output.push(builder::output_column(argument)?);
                } else if let Some(columns) = argument.scan_record_fields() {
                    output.extend(columns.iter().map(|(_, ty)| sql_types::ColumnDesc {
                        sql_type: ty.clone(),
                        nullable: true,
                    }));
                } else {
                    for (_, ty) in fields {
                        output.push(sql_types::ColumnDesc {
                            sql_type: catalog.function_type(ty)?,
                            nullable: true,
                        });
                    }
                }
                functions.push(physical_plan::RangeFunction {
                    expression,
                    width: output.len() - start,
                });
            }
            if functions.len() > 1 {
                for column in &mut output {
                    column.nullable = true;
                }
            }
            let input = if probes.is_empty() {
                None
            } else {
                let mut scopes = parents.to_vec();
                scopes.push(previous);
                let plans = build_probes(probes, &scopes, false, catalog, parameters)?;
                let mut row = Operator::draft(OperatorKind::OneRow);
                if !parents.is_empty() || !previous.is_empty() {
                    row = Operator::draft(OperatorKind::BindOuter { input: Box::new(row) });
                }
                Some(Box::new(project_arguments(&mut functions, row, plans)?))
            };
            parameters.extend(bindings.parameter_types());
            // All members of a ROWS FROM scan share one alias and column list.
            if let Some(member) = functions.first() {
                catalog.observe_function(&member.expression, &argument, &alias, &columns);
            }
            if ordinality {
                output.push(sql_types::ColumnDesc {
                    sql_type: sql_types::postgres::Oid::INT8.sql_type(),
                    nullable: false,
                });
            }
            let output = sql_types::RowLayout::new(output);
            Ok(Input {
                columns: Vec::new(),
                slots: (0..output.len() as u64).collect(),
                source: Inner::Query(Box::new(physical_plan::PhysicalPlan {
                    root: Operator {
                        output: std::sync::Arc::new(output.clone()),
                        kind: OperatorKind::FunctionScan { input, functions, ordinality },
                    },
                    output,
                })),
                origin: ColumnOrigin::default(),
            })
        }
        _ => Err(Unsupported.into()),
    }
}

// Both sides of a join may be an authorized table or an independent
// query block. Only tables expose physical keys and index probes.
fn input<C: PlanCatalog>(
    node: LogicalPlan<'_>,
    restrictions: &[query::Predicate],
    previous: &[Vec<u64>],
    parents: &[&[Vec<u64>]],
    catalog: &mut C,
    parameters: &mut std::collections::BTreeMap<usize, sql_types::SqlType>,
) -> Result<Input<C::Table, C::Index>, C::Error> {
    match node {
        LogicalPlan::Inline { input, schema, alias, name, lateral, row_presence, column_aliases, .. } => {
            // Even an empty LATERAL prefix counts as a query level when
            // resolving references to a more distant enclosing row.
            let mut child = if lateral && (!previous.is_empty() || !parents.is_empty()) {
                let mut scopes = parents.to_vec();
                scopes.push(previous);
                PhysicalPlanBuilder::new(catalog, false).build_block(*input, &scopes)?.0
            } else {
                // A derived table without LATERAL cannot see its siblings,
                // but still inherits the enclosing query's outer scopes.
                PhysicalPlanBuilder::new(catalog, false).build_block(*input, parents)?.0
            };
            if lateral {
                let width = parents.iter().flat_map(|scope| scope.iter()).chain(previous).map(Vec::len).sum();
                lateral_join::range::simplify_order(&mut child.plan.root, width);
            }
            parameters.extend(child.parameter_types);
            if row_presence {
                // Mark the final tuple after set operations, grouping and
                // projection, without changing any logical column ordinal.
                use physical_plan::{Projection, ProjectionItem};
                let mut columns = child.plan.output.columns().to_vec();
                let mut items: Vec<_> = (0..columns.len())
                    .map(|i| ProjectionItem::Forward(physical_expr::InputSlot(i))).collect();
                let presence = sql_types::ColumnDesc::new(sql_types::Oid::BOOL.sql_type(), false);
                items.push(ProjectionItem::Constant(values::ScalarValue::boolean(true), presence.clone()));
                columns.push(presence);
                child.plan.root = Operator::draft(OperatorKind::Projection {
                    input: Box::new(child.plan.root), expressions: Projection::from_items(items, 0),
                });
                child.plan.output = sql_types::RowLayout::new(columns);
            }
            let result = Input {
                columns: Vec::new(),
                slots: (1..=child.plan.output.len() as u64).collect(),
                source: Inner::Query(Box::new(child.plan)),
                origin: ColumnOrigin { schema, alias, table: name, ..Default::default() },
            };
            catalog.observe_inline(&result.origin, &result.source, &child.output_columns, &column_aliases);
            Ok(result)
        }
        _ => leaf_input(node, restrictions, previous, parents, catalog, parameters),
    }
}

fn join_inputs<C: PlanCatalog>(
    node: LogicalPlan<'_>,
    parents: &[&[Vec<u64>]],
    filters: &mut Vec<query::Predicate>,
    catalog: &mut C,
    parameters: &mut std::collections::BTreeMap<usize, sql_types::SqlType>,
) -> Result<(Operator<C::Table, C::Index>, Vec<Vec<u64>>, Vec<ColumnOrigin>), C::Error> {
    join_tree(node, parents, filters, catalog, parameters, JoinRequest::default())
}

/// Requirements supplied by the parent operator. A plain join has no
/// required order and need not build a second copy of its output layout.
#[derive(Default)]
struct JoinRequest<'a> {
    preceding: &'a [Vec<u64>],
    output_columns: Option<&'a mut Vec<sql_types::ColumnDesc>>,
    first_row: bool,
    grouped: bool,
    window: Option<&'a mut window_join::Request>,
    merge_order: Option<&'a mut Vec<(query::Expr, query::Expr)>>,
    access_path: Option<point_join::Access>,
}

// A subtree keeps the range table's absolute relation indices. Empty
// leading slot lists consume no physical columns and prevent accidental
// references to relations outside this side of the join.
fn join_tree<C: PlanCatalog>(
    mut node: LogicalPlan<'_>,
    parents: &[&[Vec<u64>]],
    filters: &mut Vec<query::Predicate>,
    catalog: &mut C,
    parameters: &mut std::collections::BTreeMap<usize, sql_types::SqlType>,
    request: JoinRequest<'_>,
) -> Result<(Operator<C::Table, C::Index>, Vec<Vec<u64>>, Vec<ColumnOrigin>), C::Error> {
    let JoinRequest {
        preceding, mut output_columns, first_row, grouped, mut window, mut merge_order, access_path,
    } = request;
    let base = preceding.len();
    let movable = (base == 0 && parents.is_empty() && catalog.join_methods().nested_loop
        && catalog.index_scans_enabled()).then(|| movable::request(&node, filters)).flatten();
    if matches!(node, LogicalPlan::OneRow) {
        return Ok((Operator::draft(OperatorKind::OneRow), Vec::new(), Vec::new()));
    }
    if parents.is_empty() && catalog.join_methods().hash && reduce::unused_extension(&node, filters) {
        let LogicalPlan::Join { left, right, conditions, .. } = node else { unreachable!() };
        let LogicalPlan::Join { left: build, right: unused, .. } = *right else { unreachable!() };
        let left = input(*left, &[], &[], parents, catalog, parameters)?;
        let build = input(*build, &[], &[], parents, catalog, parameters)?;
        // Bind the omitted input for permissions, metadata and all original
        // range slots. Only the two inputs of the anti join are executed.
        let unused = input(*unused, &[], &[], parents, catalog, parameters)?;
        let mut nulls = Vec::new();
        build.append_columns(&mut nulls)?;
        unused.append_columns(&mut nulls)?;
        for column in &mut nulls { column.nullable = true; }
        if let Some(columns) = output_columns {
            left.append_columns(columns)?;
            columns.extend_from_slice(&nulls);
        }
        let width = left.slots.len();
        let mut slots = vec![Vec::new(); base];
        slots.extend([left.slots, build.slots, unused.slots]);
        let mut bindings = PhysicalExprBuilder::correlated(parents, &slots);
        let (probe, key) = reduce::subtree_key(&conditions, width, &mut bindings).ok_or(Unsupported)?;
        let join = Operator::draft(OperatorKind::Join {
            outer: Box::new(outer_node(left.source)), inner: build.source,
            method: physical_plan::JoinMethod::Hash { outer: vec![probe], inner: key },
            condition: physical_plan::JoinCondition {
                predicates: physical_expr::ExpressionGroup::predicates(vec![bindings.predicate(&conditions[0])?]), output: physical_plan::JoinOutput::Anti,
                on_probes: Vec::new(), lateral: false, left_nulls: None, parent_width: 0,
                reuse: physical_plan::InnerReuse::Scan,
            },
        });
        let root = Operator::draft(OperatorKind::Projection { input: Box::new(join), expressions: reduce::null_extend(width, nulls) });
        slots.drain(..base);
        filters.clear();
        return Ok((root, slots, vec![left.origin, build.origin, unused.origin]));
    }
    reduce::discard_unmatched_prefix(&mut node);
    let prefer_merge = parents.is_empty() && (base == 0 || filters.is_empty())
        && reduce::outer(&mut node, filters, catalog, first_row)?;
    let request = if base == 0 && parents.is_empty() && catalog.join_methods().nested_loop
        && catalog.index_scans_enabled() {
        let reverse = match &node {
            LogicalPlan::Join { left, right, kind:query::JoinKind::Inner, .. }
                if !first_row && filters.is_empty() && !grouped => match (&**left,&**right) {
                    (LogicalPlan::Scan{table:a,..},LogicalPlan::Scan{table:b,..}) =>
                        matches!((catalog.estimated_rows(a)?,catalog.estimated_rows(b)?),
                            (Some(l),Some(r)) if r * 4.0 < l),
                    _ => false,
                },
            _ => false,
        };
        let repeated = if !first_row && catalog.memoize_enabled() {
            parameterized::repeated_lookup(&node, filters, catalog)?
        } else { None };
        repeated.or_else(|| parameterized::request(&node, first_row, reverse))
    } else { None };
    let inherited = (base == 0 && parents.is_empty() && !first_row && catalog.index_scans_enabled()
        && catalog.join_methods().nested_loop).then(|| coalesced::inherited(&node, filters)).flatten();
    let mut fixed_keys = if base == 0 && parents.is_empty() && catalog.join_methods().merge {
        full_constant::request(&node, filters)
    } else { None };
    if fixed_keys.is_some() { filters.clear(); }
    let mut inputs = Vec::new();
    while let LogicalPlan::Join { left, right, kind, conditions, on_probes, lock } = node {
        // A lock must be lifted above the completed join before planning its inputs.
        if lock.is_some() { return Err(Unsupported.into()); }
        inputs.push((*right, kind, conditions, on_probes));
        node = *left;
    }
    // Restore driver restrictions to the first prefix so its point and
    // covering paths see the same tests as the logical scan.
    let mut driver_filters = Vec::new();
    let mut pushed_point = false;
    if let LogicalPlan::Filter { input, mut predicates } = node {
        pushed_point = base == 0 && parents.is_empty() && catalog.index_scans_enabled()
            && point_join::unique_driver(catalog, &input, &predicates)?;
        // ORs already placed on the driver are local by construction.
        // Keep them separate from unplaced WHERE terms across the join.
        driver_filters = predicates.extract_if(.., |p| matches!(p, query::Predicate::Logical { .. })).collect();
        filters.extend(predicates);
        node = *input;
    }
    let ordered_extension = base == 0 && parents.is_empty() && !first_row && catalog.sort_enabled()
        && catalog.join_methods().merge && matches!(inputs.first(),
            Some((right, query::JoinKind::Left, _, _)) if sorted_inputs::forwards_join_key(right));
    // A lateral append repeatedly reads both prefix rows. Cost the
    // prefix equality using the same duplicate estimates as an ordered extension.
    let lateral_append = base == 0 && parents.is_empty() && !first_row && catalog.sort_enabled()
        && catalog.join_methods().merge && matches!(inputs.first(),
            Some((LogicalPlan::Inline { lateral: true, input, .. }, query::JoinKind::Inner, _, _))
            if reduce::is_append(input));
    let prefer_merge = if (ordered_extension || lateral_append || fixed_keys.is_some()) && inputs.len() > 1 {
        match (&node, inputs.last()) {
            (LogicalPlan::Scan { table: a, .. }, Some((LogicalPlan::Scan { table: b, relation, .. },
                query::JoinKind::Left | query::JoinKind::Inner, on, _)))
                if on.len() == 1 || fixed_keys.is_some() => {
                match on.iter().find_map(|p| access::join_equality(p, *relation)) {
                    Some((v, key)) if v.column_type.sql_type.is_signed_integer() =>
                        reduce::prefer_merge(catalog, a, v.catalog_id().ok_or(Unsupported)?.0, b, key)?,
                    _ => false,
                }
            }
            _ => false,
        }
    } else { prefer_merge };
    let input_count = inputs.len();
    let chain = base == 0 && parents.is_empty() && !first_row && input_count >= 2
        && catalog.index_scans_enabled() && catalog.join_methods().nested_loop
        && inputs.iter().all(|(_,kind,_,probes)| *kind == query::JoinKind::Left && probes.is_empty())
        && probe_chain::candidate(&node, &inputs[0].0, filters, &inputs[0].2);
    let split = match (&node, inputs.as_slice()) {
        (LogicalPlan::Scan { table: left, lock: None, .. },
         [(LogicalPlan::Scan { table: right, lock: None, .. }, query::JoinKind::Inner, conditions, probes)])
            if base == 0 && parents.is_empty() && catalog.join_methods().hash && !first_row =>
                correlated_semi::split(left, right, conditions, probes, filters, catalog)?,
        (LogicalPlan::Scan { table: left, relation: RelationIndex(0), lock: None },
         [(LogicalPlan::Scan { table: right, relation: RelationIndex(1), lock: None },
             query::JoinKind::Left, conditions, probes)])
            if base == 0 && parents.is_empty() && !first_row && filters.is_empty()
                && access_path.is_none() && catalog.join_methods().hash =>
                correlated_semi::split_left(left, right, conditions, probes, catalog)?,
        _ => None,
    };
    let numeric_pair = match (&node, inputs.as_slice()) {
        (LogicalPlan::Scan { table: left, lock: None, .. },
         [(LogicalPlan::Scan { table: right, lock: None, .. }, query::JoinKind::Inner, on, probes)])
            if base == 0 && parents.is_empty() && !first_row && filters.is_empty() && probes.is_empty()
                && catalog.memoize_enabled() && catalog.join_methods().nested_loop =>
                memoize::numeric_pair(left, right, on, catalog)?,
        _ => None,
    };
    let series_key = match (&node, inputs.as_slice()) {
        (LogicalPlan::Scan { table, .. }, [(LogicalPlan::FunctionScan { argument, probes, .. },
            query::JoinKind::Inner, on, tests)])
            if base == 0 && parents.is_empty() && filters.is_empty() && catalog.memoize_enabled()
                && !first_row && probes.is_empty() && tests.is_empty() && on.is_empty() =>
                memoize::series_key(argument, table, catalog)?,
        _ => None,
    };
    let sample_cache = match (&node, inputs.as_slice()) {
        (LogicalPlan::Scan { table, .. }, [(LogicalPlan::Inline { lateral: true, input, .. }, query::JoinKind::Inner, on, _)])
            if base == 0 && parents.is_empty() && catalog.memoize_enabled() && !first_row =>
                memoize::sample_repeats(input, table, on, catalog)?,
        _ => false,
    };
    let filtered_projection = match (&node, inputs.as_slice()) {
        (LogicalPlan::Scan { table, lock: None, .. },
         [(LogicalPlan::Inline { lateral: true, input, row_presence: false, .. },
            query::JoinKind::Left, on, probes)])
            if base == 0 && parents.is_empty() && probes.is_empty() && !filters.is_empty()
                && table.sampling.is_none() && catalog.memoize_enabled() =>
            memoize::filtered_projection(input, table, on, filters, catalog)?,
        _ => None,
    };
    let cache_key = match (&node, inputs.as_slice()) {
        _ if filtered_projection.is_some() => filtered_projection.as_ref().map(|(id, _)| *id),
        (LogicalPlan::Scan { table, .. }, [(LogicalPlan::Inline { lateral: true, input, .. }, _, _, _)])
            if parents.is_empty() && catalog.memoize_enabled() =>
                memoize::choose(input, table, base, catalog)?,
        _ => None,
    };
    let projected_lookup = match (&node, inputs.as_slice()) {
        (LogicalPlan::Scan { table, lock: None, .. },
         [(LogicalPlan::Inline { lateral: true, input, row_presence: false, .. },
            query::JoinKind::Left, on, probes)])
            if base == 0 && parents.is_empty() && probes.is_empty() && !first_row
                && cache_key.is_none() && table.sampling.is_none() && catalog.memoize_enabled() =>
            memoize::ProjectedLookup::choose(input, table, on, catalog)?,
        _ => None,
    };
    // Two readers of the same unindexed spool have equal cardinality and
    // no independent key statistics. Prefer sorting both for a complete
    // equality join, keeping the startup path for a first-row consumer.
    let binary_input = match (&node, inputs.as_slice()) {
        (LogicalPlan::Scan { table, .. }, [(_, query::JoinKind::Inner, _, _)])
            if base == 0 && parents.is_empty() && !first_row => Some(table.id),
        _ => None,
    };
    let shared_input = !first_row && matches!((&node, inputs.as_slice()),
        (LogicalPlan::Scan { table: left, .. },
         [(LogicalPlan::Scan { table: right, .. }, query::JoinKind::Inner, _, _)])
            if left.id == sql_types::Oid::INVALID && right.id == left.id && right.version == left.version);

    // With statistics, hash the smaller side of a binary full join.
    // The physical orientation never changes the SQL column layout.
    // For grouped output, a narrow preserved side can be the hash build
    // input too. Keep match bits and emit its unmatched rows on drain.
    let filtered_build = match inputs.as_slice() {
        [(right,kind,conditions,probes)] if base==0 && parents.is_empty() && !first_row && !grouped
            && catalog.join_methods().hash && !conditions.is_empty() && probes.is_empty() =>
            reduce::prefer_left_build(catalog,&node,right,*kind,filters,conditions)?,
        _=>false,
    };
    let fanout_build = match (&node, inputs.last()) {
        (LogicalPlan::Scan {table, lock: None, ..}, Some((right, query::JoinKind::Left, on, probes)))
            if base == 0 && !first_row && !grouped && parents.is_empty() && filters.is_empty()
            && on.len() == 1 && probes.is_empty() && catalog.join_methods().hash =>
            reduce::filtered_fanout(catalog, right)?.zip(catalog.estimated_rows(table)?)
                .is_some_and(|(inner, outer)| outer < inner),
        _ => false,
    };
    let preserved_build = match inputs.as_slice() {
        [(right, query::JoinKind::Left, conditions, probes)] if base == 0 && !first_row
            && parents.is_empty() && probes.is_empty() && catalog.join_methods().hash
            && matches!(filters.as_slice(), [query::Predicate::NullTest { negated: false, .. }]) =>
            reduce::build_preserved(catalog, &node, right, conditions)?,
        _ => false,
    };
    let bounded = match inputs.as_slice() {
        [(right, kind, on, probes)] if base == 0 && parents.is_empty() && !first_row
            && !grouped && probes.is_empty() && access_path.is_none() && merge_order.is_none()
            && window.is_none() && fixed_keys.is_none() =>
            bounded_join::choose(catalog, &node, right, *kind, on, filters)?,
        _ => None,
    };
    let hash_build = match (&node, inputs.as_slice()) {
        _ if bounded.is_some() => match bounded {
            Some(bounded_join::Path::Hash { build_left }) => Some(build_left),
            _ => None,
        },
        (LogicalPlan::Scan { table: left, .. },
         [(LogicalPlan::Scan { table: right, .. }, query::JoinKind::Inner, conditions, _)])
            if grouped && base == 0 && catalog.join_methods().hash && conditions.len() > 1
                && filters.is_empty() => {
            match (catalog.estimated_rows(left)?, catalog.estimated_rows(right)?) {
                (Some(l), Some(r)) if !scan_cost::cheap_rescan(l.min(r)) => Some(l < r),
                _ => None,
            }
        }
        (LogicalPlan::Scan { table: left, .. },
         [(LogicalPlan::Scan { table: right, .. }, query::JoinKind::Left, _, _)])
            if (grouped && base == 0 || base > 0 && !first_row && parents.is_empty())
                && catalog.join_methods().hash => {
            match (catalog.estimated_rows(left)?, catalog.estimated_rows(right)?) {
                (Some(l), Some(r)) if base > 0 && l < r => Some(true),
                (Some(l), Some(r)) if base == 0 && l <= r && !scan_cost::cheap_rescan(r) => Some(true),
                _ => None,
            }
        }
        (LogicalPlan::Inline { input, lateral: false, .. },
         [(LogicalPlan::Scan { table: right, .. }, query::JoinKind::Full, _, probes)])
            if base == 0 && parents.is_empty() && probes.is_empty() && !first_row && catalog.join_methods().hash => {
            // Scalar probes add columns, not rows. An unfiltered projected
            // scan retains its base estimate even when the key is computed.
            if let LogicalPlan::Project { input, columns, .. } = &**input {
                match &**input {
                    LogicalPlan::ScalarApply { outer, .. } if columns.iter().all(|t|
                        !t.expression.contains_set_returning_call()) => match &**outer {
                        LogicalPlan::Scan { table: left, .. } =>
                            catalog.estimated_rows(left)?.zip(catalog.estimated_rows(right)?)
                                .map(|(a,b)| a < b),
                        _ => None,
                    },
                    _ => None,
                }
            } else { None }
        }
        (LogicalPlan::Scan { table: left, .. },
         [(LogicalPlan::Scan { table: right, .. }, query::JoinKind::Full, _, _)])
            if base == 0 && catalog.join_methods().hash => {
            match (catalog.estimated_rows(left)?, catalog.estimated_rows(right)?) {
                (None, None) => None,
                (a, b) => Some(a.unwrap_or(f32::MAX) < b.unwrap_or(f32::MAX)),
            }
        }
        _ => None,
    };
    let reverse_first = match (&node, inputs.last()) {
        (LogicalPlan::Scan { table: left, lock: None, .. },
         Some((LogicalPlan::Scan { table: right, lock: None, .. }, query::JoinKind::Inner, on, probes)))
            if base == 0 && parents.is_empty() && !first_row && probes.is_empty() && filters.is_empty()
                && on.iter().all(|p| p.is_immutable() && access::join_keys(p, RelationIndex(1)).is_none()) =>
            product::smaller_left(left, right, catalog)?,
        _ => false,
    };
    // A repeated probe into a small relation becomes costly when it
    // sits below a further join. Build a reusable input for these paths.
    let repeated = !first_row && parents.is_empty() && (base > 0 || inputs.len() > 1);
    // With no hash or merge alternative, an analyzed small relation
    // joined to itself is cheaper to reuse than to probe once per row.
    let small_self = match (&node, inputs.as_slice()) {
        (LogicalPlan::Scan { table: a, lock: None, .. },
            [(LogicalPlan::Scan { table: b, lock: None, .. }, query::JoinKind::Inner, _, _)])
            if !first_row && base == 0 && parents.is_empty() && a.id == b.id
                && a.sampling.is_none() && b.sampling.is_none() && b.index_hints.is_none()
                && !catalog.join_methods().merge && !catalog.join_methods().hash
                && catalog.join_methods().nested_loop && catalog.seqscan_enabled() =>
            catalog.estimated_rows(b)?.is_some_and(scan_cost::cheap_rescan),
        _ => false,
    };
    let small_driver = match (&node, inputs.as_slice()) {
        (LogicalPlan::Scan { table: a, lock: None, .. },
            [(LogicalPlan::Scan { table: b, lock: None, .. }, query::JoinKind::Left, _, _)])
            if base == 0 && parents.is_empty() && a.sampling.is_none() && b.sampling.is_none()
                && b.index_hints.is_none() && catalog.index_scans_enabled() && catalog.join_methods().nested_loop =>
            matches!((catalog.estimated_rows(a)?,catalog.estimated_rows(b)?), (Some(l), Some(r)) if l * 4.0 < r),
        _ => false,
    };
    // A fixed strict unique key drives at most one pass over the
    // product. Buffering the grouped input cannot avoid any rescans.
    let single_driver = match (&node, access_path, filters.as_slice()) {
        (LogicalPlan::Scan { table, .. }, Some(point_join::Access::KeyProduct),
            [query::Predicate::Compare { left: query::Expr::Column(query::ColumnRef::Column(v)), .. }]) =>
            match v.catalog_id() {
                Some(id) => catalog.strict_join_key(table, id.0)?,
                None => false,
            },
        _ => false,
    };
    let single_group_driver = match &node {
        LogicalPlan::Scan { table, .. } if grouped && base == 0 && parents.is_empty() && inputs.len() == 1 =>
            catalog.estimated_rows(table)?.is_some_and(|n| n <= 1.0),
        _ => false,
    };
    let composite = match (&node, access_path) {
        (LogicalPlan::Scan { table, .. }, Some(point_join::Access::Composite(key)))
            if base == 0 && parents.is_empty() && catalog.index_scans_enabled()
                && catalog.join_methods().nested_loop => catalog.strict_join_key(table, key)?,
        _ => false,
    };
    let restricted_driver = base == 0 && parents.is_empty() && !grouped && !filters.is_empty()
        && filters.iter().all(|p| matches!(p, query::Predicate::NullTest { row_width: None,
            negated: true, operand: query::Expr::Column(query::ColumnRef::Column(v))
        } if v.relation.0 == 0))
        && inputs.iter().all(|(input,kind,_,probes)| *kind == query::JoinKind::Inner
            && probes.is_empty() && matches!(input, LogicalPlan::Scan { lock: None, .. }));
    let first_rows = match &node {
        LogicalPlan::Scan { table, .. } if (repeated || restricted_driver)
            && (base == 0 || !filters.is_empty()) =>
            catalog.estimated_rows(table)?,
        LogicalPlan::Inline { .. } if repeated => reduce::filtered_fanout(catalog, &node)?,
        _ => None,
    };
    // An unrestricted chain of left joins cannot emit fewer rows than
    // its driver. Use that lower bound even inside a materialized branch,
    // where earlier tables occupy empty slot lists.
    let driver_floor = if repeated && !grouped && filters.is_empty()
        && catalog.join_methods().hash && catalog.seqscan_enabled()
        && inputs.iter().all(|(_, kind, _, probes)| *kind == query::JoinKind::Left && probes.is_empty())
    {
        match shape::logical_scan(&node) {
            Some((_, table)) => {
                if base == 0 { first_rows } else { catalog.estimated_rows(table)? }
            }
            _ => None,
        }
    } else { None };
    let mut estimates = reduce::ProbeEstimate::new(first_rows, base);
    if let (true, LogicalPlan::Scan { table, .. }) = (restricted_driver, &node) {
        estimates.driver_statistics(catalog, table, filters)?;
    }
    let mut slots = vec![Vec::new(); base];
    // A LATERAL first operand binds the preceding row supplied by the
    // caller. It is not a local input to the join, even on a FULL miss.
    let parameterized = base > 0 && matches!(node, LogicalPlan::Inline { lateral:true, .. });
    let single = match access_path {
        Some(point_join::Access::Single(request)) if base == 0 && parents.is_empty() => Some(request),
        _ => None,
    };
    let full_key = single.and_then(single_row::Request::full_scan_key);
    let single_estimate = match (&node, full_key) {
        (LogicalPlan::Scan { table, .. }, Some(key)) if catalog.seqscan_enabled() =>
            Some((key, catalog.analyzed_rows(table)?, catalog.estimated_payload(table)?)),
        _ => None,
    };
    let cover_key = match (&node, access_path) {
        (LogicalPlan::Scan { table, .. }, Some(point_join::Access::Driver(key)))
            if repeated && base == 0 && catalog.index_scans_enabled() && catalog.join_methods().hash =>
            Some((key, catalog.estimated_payload(table)?)),
        _ => None,
    };
    let outer = input(node, &[], if parameterized { preceding } else { &slots }, parents, catalog, parameters)?;
    let single = single.filter(|_| single_estimate.is_none_or(|(key, rows, payload)|
        rows.is_some_and(|n| scan_cost::prefer_covering(n, payload, &outer.columns, &[key], catalog.random_page_cost()))));
    if let Some(columns) = output_columns.as_deref_mut() { outer.append_columns(columns)?; }
    let mut gated_columns = Vec::new();
    if fixed_keys.as_ref().is_some_and(|steps| steps.iter().flatten().any(|s| s.gate.is_some())) {
        outer.append_columns(&mut gated_columns)?;
    }
    let mut projected = Vec::new();
    if inputs.len() != 1 || !filters.is_empty() { merge_order = None; }
    let ordered_full = base == 0 && matches!(inputs.as_slice(),
        [(LogicalPlan::Inline{lateral:false,..},query::JoinKind::Full,_,_)])
        && matches!(outer.source, Inner::Table(_));
    let function_right = base == 0 && parents.is_empty() && catalog.join_methods().nested_loop
        && matches!(&outer.source, Inner::Query(q) if matches!(q.root, Operator { kind: OperatorKind::FunctionScan { .. }, .. }))
        && matches!(inputs.last(), Some((LogicalPlan::Inline { lateral:false, .. }, query::JoinKind::Right, ..)));
    let mut startup_product = if base == 0 && parents.is_empty() && catalog.join_methods().nested_loop
        && matches!(inputs.as_slice(), [(LogicalPlan::Scan { .. }, query::JoinKind::Right, tests, probes)]
            if probes.is_empty() && matches!(tests.as_slice(),[query::Predicate::Truth(query::Expr::Boolean(true))]))
    {
        product::startup(filters)
    } else { None };
    let reverse = match access_path {
        Some(point_join::Access::Reverse(path)) if base == 0 && parents.is_empty()
            && catalog.join_methods().nested_loop && catalog.index_scans_enabled() => Some(path),
        _ => None,
    };
    if request.is_some() || merge_order.is_some() || ordered_full || function_right || single.is_some()
        || startup_product.is_some() || reverse.is_some() {
        outer.append_columns(&mut projected)?;
    }
    let driver = if base == 0 && parents.is_empty() && !first_row && !grouped && filters.is_empty()
        && catalog.join_methods().nested_loop
    {
        match inputs.as_slice() {
            [(right,query::JoinKind::Inner,tests,probes)] if tests.is_empty() && probes.is_empty() =>
                lateral_join::driver::request(catalog, &outer.source, right),
            _ => None,
        }
    } else { None };
    let covering = cover_key.filter(|&(key, payload)| !catalog.seqscan_enabled()
        || first_rows.is_some_and(|n| scan_cost::prefer_covering(n, payload, &outer.columns, &[key], catalog.random_page_cost())));
    let mut root = outer_node(outer.source);
    slots.push(outer.slots);
    let mut origins = vec![outer.origin];
    let preserve_right = |kind| matches!(kind, query::JoinKind::Full | query::JoinKind::Right);
    let nullable_prefix = inputs.iter().any(|(_, kind, _, _)| preserve_right(*kind));
    let derived = match access_path {
        Some(point_join::Access::Derived(req)) if base == 0 && parents.is_empty()
            && catalog.index_scans_enabled() && catalog.join_methods().nested_loop => Some(req),
        _ => None,
    };
    let projected_key = matches!(access_path, Some(point_join::Access::ProjectedKey));
    let fixed_group = matches!(access_path, Some(point_join::Access::FixedGroup));
    let key_product = matches!(access_path, Some(point_join::Access::KeyProduct));
    let point_access = matches!(access_path, Some(point_join::Access::Lookup | point_join::Access::KeyProduct))
        && catalog.index_scans_enabled() && catalog.join_methods().nested_loop;
    let covered_driver = match covering {
        Some((key, _)) => point_join::cover_driver(catalog, &mut root, key)?,
        None => false,
    };
    let inject = base==0 && parents.is_empty() && filters.is_empty() && !first_row && catalog.join_methods().hash
        && matches!(inputs.as_slice(),[(LogicalPlan::Inline{lateral:true,..},query::JoinKind::Left,..),
            (LogicalPlan::Scan{lock:None,..},query::JoinKind::Inner,..)]);
    let buffered = base == 0 && parents.is_empty() && !first_row && filters.is_empty()
        && matches!(inputs.as_slice(),[(LogicalPlan::Join{..},query::JoinKind::Left,..),
            (LogicalPlan::Scan{lock:None,..},query::JoinKind::Left,..)]);
    // Keep both producers when a parameterized LEFT join can move
    // predicates from its right input to the complete prefix.
    let keep_units = base==0 && parents.is_empty() && !first_row
        && matches!(inputs.as_slice(),[(LogicalPlan::Inline{lateral:true,..},query::JoinKind::Left,..),
            (LogicalPlan::Inline{lateral:false,..},query::JoinKind::Inner,..)])
        && lateral_join::unit::constant(&root);
    let mut middle_columns=Vec::new();
    let binary = base == 0 && inputs.len() == 1;
    for (right, kind, mut conditions, mut on_probes) in inputs.into_iter().rev() {
        let anti = kind == query::JoinKind::Anti;
        let preserve_left = matches!(kind, query::JoinKind::Left | query::JoinKind::Full);
        let left_nulls = preserve_right(kind).then(|| slots.iter().map(Vec::len).sum());
        // A comparison on the completed prefix can run before opening the
        // next probe. Never move WHERE into the nullable side's ON clause.
        let trailing_product = kind == query::JoinKind::Inner && slots.len() > 1
            && conditions.is_empty() && on_probes.is_empty() && matches!(right, LogicalPlan::Scan { .. });
        let prefix = access::JoinPrefix { width: slots.len(), kind, nullable: nullable_prefix };
        let mut early = prefix.take_filters(filters, trailing_product, restricted_driver);
        early.append(&mut driver_filters);
        if !early.is_empty() {
            estimates.filter(&early);
            if key_product && point_access && slots.len() == 1 {
                point_join::seek_covered(catalog, &mut root, &early)?;
            } else if (pushed_point || composite || point_access || fixed_group && catalog.index_scans_enabled() || derived.is_some() || movable.is_some() || inherited.is_some() || chain) && slots.len() == 1 {
                point_join::seek(catalog, &mut root, &early, inherited.is_some() || chain)?;
            }
            let mut bindings = PhysicalExprBuilder::join(slots.iter().map(Vec::as_slice).collect());
            let predicates = early.iter().map(|p| bindings.predicate(p)).collect::<Result<_, _>>()?;
            parameters.extend(bindings.parameter_types());
            root = Operator::draft(OperatorKind::Filter { input: Box::new(root), predicates: physical_expr::ExpressionGroup::predicates(predicates)});
            // A prefix filter on a projected marker can reject its
            // null extension before a later join hides that boundary.
            if base == 0 && parents.is_empty() {
                memoize::reject_missing(&mut root, &slots, catalog.memoize_enabled());
            }
        }
        let relation = RelationIndex(slots.len());
        let mut first = &right;
        while let LogicalPlan::Join { left, .. } = first {
            first = left;
        }
        // A preserved LATERAL input cannot depend on this join's left
        // side. Its parameters belong to the enclosing join, so open it
        // once per enclosing row, even when the local left side is empty.
        let preserved_inline = preserve_right(kind)
            && matches!(right, LogicalPlan::Inline { lateral: true, .. });
        let external = !preserved_inline && base > 0 && lateral_join::reads_prefix(&right, base);
        let mut lateral = !preserved_inline && matches!(first, LogicalPlan::Inline { lateral: true, .. })
            || matches!(&right, LogicalPlan::FunctionScan { probes, .. } if !probes.is_empty())
            || matches!(&right,LogicalPlan::Join{..}) && lateral_join::reads_prefix(&right,slots.len());
        if left_nulls.is_some()
            && (lateral
                || matches!(&right, LogicalPlan::FunctionScan { argument, .. } if argument.depends_on_row()))
        {
            return Err(Unsupported.into());
        }
        // On a small analyzed inner table the startup cost of repeated
        // probes dominates. Reuse its rows or hash them for a filtered join.
        let right_rows = match &right {
            LogicalPlan::Scan { table, .. } if preserve_left && left_nulls.is_none() => catalog.estimated_rows(table)?,
            _ => None,
        };
        let candidate_table = match &right {
            LogicalPlan::Scan { table, .. } if right_rows.is_some() && !on_probes.is_empty()
                && kind == query::JoinKind::Left && !lateral => Some(table.clone()),
            _ => None,
        };
        let buffer_scan = binary && !first_row && parents.is_empty()
            && kind == query::JoinKind::Inner && !lateral && on_probes.is_empty()
            && matches!(&root, Operator { kind: OperatorKind::Projection { input, .. }, .. }
                if matches!(input.as_ref(), Operator { kind: OperatorKind::IndexNestedLoopJoin(_), .. }))
            && match &right {
                LogicalPlan::Scan { table, lock: None, .. } if table.sampling.is_none() =>
                    catalog.estimated_rows(table)?.is_some_and(scan_cost::cheap_rescan),
                _ => false,
            };
        // A simple immutable projection can share the same scan buffer
        // as a base table. Keep volatile and parameterized inputs local.
        let projected_scan = matches!(&right, LogicalPlan::Inline {input,lateral:false,..}
            if matches!(&**input,LogicalPlan::Project{input,columns,..}
                if matches!(&**input, LogicalPlan::Scan{lock:None,..})
                    && columns.iter().all(|p|p.expression.is_immutable()
                        && !p.expression.contains_set_returning_call())));
        let group_scan = if single_group_driver && projected_scan {
            grouping::scan_width(&right, catalog)
        } else { None };
        let lateral_groups = if binary && kind == query::JoinKind::Left && lateral
            && parents.is_empty() && catalog.join_methods().hash && catalog.join_methods().partitionwise
            && catalog.join_methods().nested_loop && !first_row {
            lateral_join::partitions::Groups::choose(&right, catalog)
        } else { None };
        let partition_widths = if binary && kind == query::JoinKind::Left && lateral
            && parents.is_empty() && catalog.join_methods().hash {
            lateral_join::qualify::partition_widths(&right, catalog)
        } else { None };
        let driver_keys = if binary && kind == query::JoinKind::Left && lateral && parents.is_empty() {
            lateral_join::qualify::driver_keys(&right)
        } else { None };
        let group_fields = retained_group::direct_columns(&right);
        let probe_rows = match &right {
            LogicalPlan::Scan { table, .. } if restricted_driver && repeated => catalog.estimated_rows(table)?,
            _ => right_rows,
        };
        let rescan = estimates.extend(probe_rows, &conditions) && !full_keys::singleton(&root);
        let single_pass_product = preserve_left && !first_row && !lateral && rescan
            && product::single_pass(&right, catalog)?;
        // A non-indexed inequality revisits the entire inner scan. Cost
        // buffering its rows once, before consuming the logical table.
        let range_size = match (&right, right_rows, conditions.as_slice()) {
            (LogicalPlan::Scan { table, .. }, Some(rows),
             [test @ query::Predicate::Compare { operator, left, right, .. }])
                if repeated && rescan && preserve_left && on_probes.is_empty() && test.is_immutable()
                    && left.sql_type().is_some_and(|t| t.is_signed_integer())
                    && right.sql_type().is_some_and(|t| t.is_signed_integer())
                    && matches!(access::key_comparison(*operator), Some(query::Comparison::Lt
                        | query::Comparison::Gt | query::Comparison::Le | query::Comparison::Ge)) =>
                Some((rows, catalog.estimated_payload(table)?)),
            _ => None,
        };
        let small = small_self || right_rows.is_some_and(scan_cost::cheap_rescan);
        let empty = preserve_left && left_nulls.is_none() && on_probes.is_empty()
            && matches!(conditions.as_slice(), [query::Predicate::Truth(e)] if e.is_null_literal()
                || matches!(e, query::Expr::Boolean(false))
                || matches!(e, query::Expr::Call { function: query::Function::Cast, operands, .. }
                    if matches!(operands.as_ref(), [query::Expr::Null])));
        let order_column = sorted_inputs::order_column(&right);
        let mut subtree = None;
        let singleton_left = kind == query::JoinKind::Left
            && (full_keys::singleton(&root) || matches!(&root, Operator { kind: OperatorKind::Values { rows }, .. } if rows.len() == 1));
        // Keep the table available for index probes and hash key binding.
        // Wrapping it in a subplan here would hide both access paths.
        let (right, local_filters) = match right {
            LogicalPlan::Filter { input, predicates } => (*input, predicates),
            input => (input, Vec::new()),
        };
        let mut scan_only = false;
        let mut inner = if matches!(right, LogicalPlan::Join { .. }) {
            let mut columns = Vec::new();
            let impossible = reduce::impossible_branch(&right);
            let mut right_filters = if kind == query::JoinKind::Left && parents.is_empty()
                && on_probes.is_empty() && (catalog.join_methods().hash && reduce::unused_extension(&right, &conditions)
                    || !lateral && !matches!(access_path, Some(point_join::Access::NestedKey {..}))
                        && reduce::preserved_restriction(&right, &conditions, relation.0)) {
                std::mem::take(&mut conditions)
            } else { Vec::new() };
            let (root, child_slots, child_origins) = join_tree(
                right, parents, &mut right_filters, catalog, parameters,
                JoinRequest { preceding: &slots, output_columns: Some(&mut columns), ..Default::default() },
            )?;
            if !right_filters.is_empty() { return Err(Unsupported.into()); }
            // Bind first to keep the original null-extension widths, range
            // slots, and table-handle consumption even when no row can pass.
            let root = if impossible {
                let predicates = super::false_gate();
                catalog.observe_empty_join(&predicates[0], &root, None);
                Operator::draft(OperatorKind::Filter {
                    input: Box::new(Operator::draft(OperatorKind::OneRow)),
                    predicates,
                })
            } else { root };
            subtree = Some((child_slots, child_origins));
            Input {
                columns: Vec::new(),
                slots: Vec::new(),
                origin: ColumnOrigin::default(),
                source: Inner::Query(Box::new(physical_plan::PhysicalPlan {
                    root, output: sql_types::RowLayout::new(columns),
                })),
            }
        } else {
            // Only inner-local, immutable restrictions can prune the
            // nullable probe side. Keep the original ON tests for recheck.
            let mut restrictions = Vec::new();
            if (anti || singleton_left) && matches!(right, LogicalPlan::Scan { .. }) {
                for p in &conditions {
                    if let query::Predicate::Compare {
                        left: query::Expr::Column(query::ColumnRef::Column(var)),
                        right, ..
                    } = p {
                        if var.relation == relation && p.is_immutable() && !right.depends_on_row()
                            && !right.references_outer() && !right.uses_parameter()
                            && right.try_return_type() == Some(&var.column_type.sql_type)
                        {
                            restrictions.push(p.clone());
                        }
                    }
                }
            }
            scan_only = singleton_left && !conditions.is_empty() && restrictions.len() == conditions.len();
            let restrictions = if local_filters.is_empty() { &restrictions } else { &local_filters };
            if preserved_inline {
                input(right, restrictions, preceding, parents, catalog, parameters)?
            } else if external {
                // The sibling rows are in the same SQL scope, even when
                // a binary join lives inside another join's right subtree.
                let mut visible=slots.clone();
                visible[..base].clone_from_slice(preceding);
                input(right, restrictions, &visible, parents, catalog, parameters)?
            } else {
                input(right, restrictions, &slots, parents, catalog, parameters)?
            }
        };
        if (inject || buffered) && slots.len()==1 {
            inner.append_columns(&mut middle_columns)?;
        }
        // Test right-only restrictions after the lateral projection (and
        // its LIMIT/OFFSET), before copying results into the join buffer.
        // A nullable right side must still be tested after null extension.
        if lateral && !nullable_prefix && on_probes.is_empty() && parents.is_empty() {
            if let Inner::Query(plan) = &mut inner.source {
                let local = if kind == query::JoinKind::Inner && conditions.is_empty() {
                    prefix.take_lateral_filters(filters, relation.0)
                } else if let Some((_, test)) = &filtered_projection {
                    vec![test.clone()]
                } else {
                    Vec::new()
                };
                if !local.is_empty() {
                    let mut layout = vec![&[][..]; relation.0];
                    layout.push(inner.slots.as_slice());
                    let mut bindings = PhysicalExprBuilder::join(layout);
                    let predicates = local.iter().map(|p| bindings.predicate(p)).collect::<Result<_, _>>()?;
                    parameters.extend(bindings.parameter_types());
                    let child = std::mem::replace(&mut plan.root, Operator::draft(OperatorKind::OneRow));
                    plan.root = Operator::draft(OperatorKind::Filter { input: Box::new(child), predicates: physical_expr::ExpressionGroup::predicates(predicates)});
                }
            }
        }
        // Local predicates on an optional table must be tested before
        // null extension. For independent products they can likewise
        // run at the scan, without materializing a joined tuple.
        let scan_tests = if !lateral && parents.is_empty() && on_probes.is_empty()
            && matches!(inner.source, Inner::Table(_)) && left_nulls.is_none()
        {
            if scan_only || projected_key && slots.len()==1 && kind==query::JoinKind::Left {
                Some(&mut conditions)
            } else if binary && kind==query::JoinKind::Inner && conditions.is_empty()
                && matches!(&root,Operator { kind: OperatorKind::Projection {input,..}, .. }
                    if matches!(input.as_ref(),Operator { kind: OperatorKind::Filter{..}, .. })) {
                Some(&mut *filters)
            } else { None }
        } else { None };
        let mut filtered_scan = false;
        if let Some(tests) = scan_tests.filter(|tests| !tests.is_empty()
            && (scan_only || tests.iter().all(|p|product::local_filter(p)==Some(relation.0)))) {
            inner = product::filtered_scan::<C>(inner, relation.0, tests, parameters)?;
            tests.clear();
            filtered_scan = true;
        }
        if let Some(output_columns) = output_columns.as_deref_mut().filter(|_| !anti) {
            if preserve_right(kind) {
                for column in output_columns.iter_mut() { column.nullable = true; }
            }
            let start = output_columns.len();
            inner.append_columns(output_columns)?;
            if preserve_left {
                for column in &mut output_columns[start..] { column.nullable = true; }
            }
        }
        if let Some(split) = &split {
            if split.can_bind(catalog, &root, &inner.source, &on_probes)? {
                let Some((_, crate::ScalarProbe::Rows(probe))) = on_probes.pop() else { return Err(Unsupported.into()) };
                let keys = input(probe.input, &[], &[], &[], catalog, parameters)?;
                let root = split.join(root, &slots[0], inner.source, &inner.slots, keys)?;
                slots.push(inner.slots);
                origins.push(inner.origin);
                return Ok((root, slots, origins));
            }
        }
        if composite && !lateral && subtree.is_none() && on_probes.is_empty()
            && point_join::composite(catalog, &mut inner, &slots[0], relation, &conditions)?
        {
            conditions.clear();
            lateral = true;
        }
        if binary && matches!(access_path, Some(point_join::Access::KeyAlternatives))
            && !lateral && parents.is_empty() && on_probes.is_empty() && subtree.is_none()
            && catalog.index_scans_enabled() && catalog.join_methods().nested_loop && !small
        {
            lateral = or_join::alternatives(catalog, &mut inner, &slots[0], kind, &mut conditions, filters)?;
        }
        let scan_bitmap = binary && !catalog.seqscan_enabled() && parents.is_empty() && !lateral
            && subtree.is_none() && kind == query::JoinKind::Left && catalog.join_methods().nested_loop;
        let bitmap_anti = scan_bitmap && on_probes.is_empty()
            && bitmap_join::exclusion(catalog, &mut inner, relation, &conditions, filters, right_rows)?;
        let bitmap_probes = scan_bitmap && !catalog.index_scans_enabled() && !on_probes.is_empty();
        if bitmap_probes {
            bitmap_join::full(catalog, &mut root)?;
            bitmap_join::full_inner(catalog, &mut inner)?;
        }
        let mut pushed = false;
        if kind == query::JoinKind::Left && !lateral && subtree.is_none() {
            if catalog.join_methods().hash {
                (inner, pushed) = correlated_semi::restrict_right(inner, relation, right_rows,
                    candidate_table.as_ref(), &mut conditions,
                    &mut on_probes, catalog, parameters)?;
            }
            if !pushed {
                (inner, pushed) = anti::restrict_right(inner, relation, &mut conditions, &mut on_probes,
                    catalog, parameters)?;
            }
        }
        if let Some(step) = fixed_keys.as_mut().and_then(Vec::pop).flatten() {
            let gate = if let Some(test) = &step.gate {
                let (ids, probes) = on_probes.into_iter().unzip();
                let probes = build_probes(probes, &[], false, catalog, parameters)?;
                let predicate = PhysicalExprBuilder::join(Vec::new()).with_scalar_ids(ids).predicate(test)?;
                Some(full_constant::Gate { probes, predicate })
            } else { None };
            let (joined, fields, origin) = step.build::<C>(catalog, root, &slots, inner, gate, std::mem::take(&mut gated_columns), prefer_merge)?;
            root = joined;
            slots.push(fields);
            origins.push(origin);
            continue;
        }
        let expression_path = if binary && kind == query::JoinKind::Inner && !first_row && !lateral
            && !catalog.locks_rows()
            && catalog.join_methods().nested_loop && catalog.index_scans_enabled()
        {
            expression_probe::choose(
                catalog, &root, &slots[0], &inner.source, &conditions, &on_probes,
            )?
        } else { None };
        if let Some(path) = expression_path {
            let (ids, probes) = on_probes.into_iter().unzip();
            let local = [Vec::new(), inner.slots.clone()];
            let mut lower = PhysicalExprBuilder::correlated(parents, &local).with_scalar_ids(ids);
            let key = lower.expression(path.expression)?;
            parameters.extend(lower.parameter_types());
            // Independent subplans have no inputs from either side of the join.
            let probes = build_probes(probes, &[], false, catalog, parameters)?;
            let prefix = parents.iter().flat_map(|scope| scope.iter()).map(Vec::len).sum();
            let widths = (slots[0].len(), inner.slots.len());
            root = path.build(root, inner.source, widths, prefix, key, probes)?;
            slots.push(inner.slots);
            origins.push(inner.origin);
            return Ok((root, slots, origins));
        }
        if let Some(request) = &request {
            if let Some(reuse) = request.bind(&mut root, &inner, catalog)? {
                let mut bindings = PhysicalExprBuilder::join(vec![&[], &inner.slots]);
                let predicates = request.filters.iter().map(|p| bindings.predicate(p)).collect::<Result<Vec<_>, _>>()?;
                parameters.extend(bindings.parameter_types());
                // The memoized request includes the complete WHERE list.
                if matches!(reuse, physical_plan::InnerReuse::Memoize { .. }) { filters.clear(); }
                let joined = parameterized::reverse(root, inner.source, projected, inner.slots.len(), reuse, predicates);
                slots.push(inner.slots);
                origins.push(inner.origin);
                return Ok((joined, slots, origins));
            }
        }
        if let Some(path) = &inherited {
            lateral |= path.apply(catalog, &slots, &mut inner)?;
        }
        let methods = catalog.join_methods();
        let ordered = if binary && !first_row && kind == query::JoinKind::Inner
            && !lateral && parents.is_empty() && on_probes.is_empty() && early.is_empty()
            && methods.merge && !methods.hash && !methods.nested_loop && catalog.index_scans_enabled()
            && !filters.is_empty() {
            merge_group::partial(catalog, &mut root, &slots[0], &mut inner, &conditions, filters)?
        } else { None };
        let mut probe = None;
        let mut index_probe = None;
        // A WHERE equality can constrain the inner side of an inner join.
        // Never use a post-join filter to decide whether a left join matched.
        // Keep every original predicate as a residual check.
        let candidates = conditions.iter().chain(filters.iter().filter(|_| !anti && !preserve_left && !nullable_prefix))
            .filter(|_| left_nulls.is_none());
        use physical_plan::JoinMethod;
        let unmatched_key = if binary && kind == query::JoinKind::Left
            && !lateral && on_probes.is_empty() && parents.is_empty() && !first_row
            && methods.hash && (subtree.is_some() || matches!(inner.source, Inner::Table(_))) {
            let ids = subtree.as_ref().map_or(&inner.slots, |(s, _)| &s[0]);
            reduce::unmatched_key(catalog, filters, &conditions, relation, &inner.source, ids)?
        } else { None };
        let keys = candidates.clone().find_map(|p| access::join_keys(p, relation));
        let widen = keys.is_none() && methods.hash;
        let keys = keys.or_else(|| {
            if !widen { return None; }
            candidates.into_iter().find_map(|p| access::hash_equality(p, relation))
                .map(|(outer, inner)| (vec![outer], inner))
        });
        let hash_pairs = |build_left, names: bool| {
            let keys = conditions.iter().filter_map(|condition| {
                let (var, id) = access::join_equality(condition, relation)?;
                let eligible = if names {
                    matches!(condition, query::Predicate::Compare {
                        operator: query::ComparisonOperator::Catalog(proc), ..
                    } if proc.oid == sql_types::postgres::builtins::procedure::NAMEEQ)
                } else {
                    var.column_type.sql_type.builtin() == Some(sql_types::Oid::INT4)
                };
                if !eligible || var.relation.0 != base {
                    return None;
                }
                let left = match var.identity {
                    query::ColumnIdentity::Catalog(id) => slots[base].iter().position(|n| *n == id.0)?,
                    query::ColumnIdentity::Output(i) if i.0 < slots[base].len() => i.0,
                    _ => return None,
                };
                let right = inner.slots.iter().position(|n| *n == id)?;
                Some((InputSlot(left), InputSlot(right)))
            }).collect::<Vec<_>>();
            if keys.is_empty() || (!names && !preserve_left && keys.len() < 2 && bounded.is_none()) {
                return None;
            }
            Some(JoinMethod::HashPairs {
                keys, build_left, widths: (slots[base].len(), inner.slots.len()),
            })
        };
        let mut method = ordered.or_else(|| hash_build.and_then(|left| hash_pairs(left, false)));
        if method.is_none() && methods.hash && binary && !lateral && !first_row && parents.is_empty()
            && kind == query::JoinKind::Inner && on_probes.is_empty() && matches!(inner.source, Inner::Table(_))
        {
            method = hash_pairs(false, true);
        }
        if method.is_none() && !lateral && left_nulls.is_none() && matches!(inner.source, Inner::Table(_))
            && !prefer_merge && !covered_driver
            && matches!(driver_floor.zip(right_rows), Some((left, right)) if !scan_cost::cheap_rescan(right) && left >= right)
        {
            let widths = (slots.iter().map(Vec::len).sum(), inner.slots.len());
            let mut inputs: Vec<_> = slots.iter().map(Vec::as_slice).collect();
            inputs.push(inner.slots.as_slice());
            method = reduce::hash_right_prefix(&conditions, widths, &mut PhysicalExprBuilder::join(inputs));
        }
        let build_driver = preserved_build || fanout_build && slots.len() == 1;
        if build_driver || unmatched_key.is_some() && subtree.is_some() {
            let mut inputs = slots.clone();
            if let Some((child, _)) = &subtree {
                inputs.extend_from_slice(child);
            } else {
                inputs.push(inner.slots.clone());
            }
            let mut bindings = PhysicalExprBuilder::correlated(parents, &inputs);
            let width = slots[0].len();
            if let Some((probe, key)) = reduce::subtree_key(&conditions, width, &mut bindings) {
                method = Some(if build_driver {
                    JoinMethod::HashPairs {
                        keys: vec![(probe, key)], build_left: true,
                        widths: (width, inputs[1..].iter().map(Vec::len).sum()),
                    }
                } else {
                    JoinMethod::Hash { outer: vec![probe], inner: key }
                });
            }
        }
        if filtered_build && method.is_none() {
            // Bind both base and projected keys in the final slot layout.
            let mut inputs = slots.clone();
            inputs.push(inner.slots.clone());
            let mut bindings = PhysicalExprBuilder::correlated(parents, &inputs);
            if let Some(pair) = reduce::subtree_key(&conditions, slots[0].len(), &mut bindings) {
                method = Some(JoinMethod::HashPairs {
                    keys: vec![pair], build_left: true,
                    widths: (slots[0].len(), inner.slots.len()),
                });
            }
        }
        if let (Inner::Table(handle), Some((outer_keys, key))) = (&inner.source, keys.filter(|_| method.is_none() && bounded.is_none())) {
            let outer_slots = outer_keys.iter().map(|outer_key| {
                let pos = outer_key.relation.0;
                let offset = slots[..pos].iter().map(Vec::len).sum::<usize>();
                let index = match outer_key.identity {
                    query::ColumnIdentity::Catalog(id) => slots[pos].iter().position(|n| *n == id.0),
                    query::ColumnIdentity::Output(query::OutputOrdinal(i)) if i < slots[pos].len() => Some(i),
                    _ => None,
                }.ok_or(Unsupported)?;
                Ok(InputSlot(offset + index))
            }).collect::<Result<Vec<_>, Unsupported>>()?;
            let ty = &outer_keys[0].column_type.sql_type;
            // A disabled nested loop remains legal if neither of the other
            // methods can evaluate the bound equality.
            let frequency = methods.hash && matches!(access_path, Some(point_join::Access::Frequency));
            let want_loop = !frequency && !covered_driver && unmatched_key.is_none() && !widen && (methods.nested_loop || !ty.is_signed_integer()
                || !(methods.hash || (methods.merge && outer_slots.len() == 1)));
            if let (true, [slot], Some(primary)) =
                (want_loop && !small && catalog.index_scans_enabled(), outer_slots.as_slice(), inner.origin.primary_key)
            {
                if primary == key && ty.is_integer() {
                    probe = Some(*slot);
                }
                index_probe = catalog.index(handle, |_| true, |id, _| (id == key).then_some(*slot))?;
            }
            // Signed integer indexes encode the whole i64 key. A wider
            // argument need not be narrowed to the indexed SQL type.
            if widen && small_driver && !small && !lateral && unmatched_key.is_none() {
                if let [slot] = outer_slots.as_slice() {
                    index_probe = catalog.covering_index(handle, &[key], &[key])?
                        .filter(|path| path.positions == [0]).map(|path| (path.storage, *slot));
                }
            }
            if index_probe.is_none() && probe.is_none()
                && (!want_loop || !small || repeated || !filters.is_empty()) && ty.is_signed_integer()
            {
                if let Some(i) = inner.slots.iter().position(|id| *id == key) {
                    let inner_width = inner.slots.len();
                    let inner = InputSlot(i);
                    let sort_shared = shared_input && methods.merge && outer_slots.len() == 1;
                    // A work table changes cardinality at every iteration.
                    // Avoid sizing a hash table from one transient level.
                    // For two spools the fixed input can be hashed instead.
                    let work = catalog.is_working_table(handle) && binary_input.is_some()
                        && outer_slots.len() == 1;
                    let fixed_spool = binary_input == Some(sql_types::Oid::INVALID);
                    if work && fixed_spool && methods.hash && ty.oid() == sql_types::Oid::INT4 {
                        method = Some(JoinMethod::HashPairs {
                            keys: vec![(outer_slots[0], inner)], build_left: true,
                            widths: (slots[0].len(), inner_width),
                        });
                    } else if widen || methods.hash && !prefer_merge && !sort_shared
                        && !(work && !fixed_spool && methods.merge) {
                        method = Some(JoinMethod::Hash { outer: outer_slots, inner });
                    } else if let (true, [outer]) = (methods.merge, outer_slots.as_slice()) {
                        method = Some(JoinMethod::Merge { keys: vec![(*outer, inner)] });
                    }
                }
            }
        }
        if !local_filters.is_empty() {
            if probe.is_some() || index_probe.is_some() {
                // Probe the physical table directly and recheck on matches.
                conditions.extend(local_filters);
            } else {
                inner = product::filtered_scan::<C>(inner, relation.0, &local_filters, parameters)?;
            }
        }
        // With a filtered driver, a null-only extension adds no probes.
        // A tiny next input can be scanned once per surviving row.
        if base > 0 && small && methods.nested_loop && kind == query::JoinKind::Left
            && matches!(method, Some(JoinMethod::Hash { .. })) && matches!(&root,
                Operator { kind: OperatorKind::Join { outer, condition, .. }, .. } if condition.reuse == physical_plan::InnerReuse::Empty
                    && matches!(outer.as_ref(), Operator { kind: OperatorKind::Filter { .. }, .. })) {
            method = Some(JoinMethod::NestedLoop { probe: None });
        }
        let mut unmatched = false;
        if bitmap_anti {
            filters.clear();
            unmatched = true;
        }
        if matches!(method, Some(JoinMethod::Hash { .. } | JoinMethod::HashPairs { build_left: true, .. })) {
            if let Some(key) = unmatched_key {
                if subtree.is_none() {
                    let slot = inner.slots.iter().position(|id| *id == key).ok_or(Unsupported)?;
                    reduce::cover_key(catalog, &mut inner.source, &inner.slots, &inner.columns, InputSlot(slot))?;
                }
                unmatched = true;
                filters.clear();
            }
        }
        let null_columns = if unmatched || projected_lookup.is_some() {
            let mut columns = Vec::new();
            inner.append_columns(&mut columns)?;
            for column in &mut columns { column.nullable = true; }
            Some(columns)
        } else {
            None
        };
        let output = if anti || unmatched {
            physical_plan::JoinOutput::Anti
        } else if preserve_left {
            let null_width = subtree.as_ref().map_or(inner.slots.len(), |(slots, _)| slots.iter().map(Vec::len).sum());
            physical_plan::JoinOutput::PreserveLeft { null_width }
        } else {
            physical_plan::JoinOutput::Matches
        };
        if method.is_none() && subtree.is_none() && methods.hash && matches!(inner.source, Inner::Query(_)) && left_nulls.is_none() && !lateral {
            method = conditions.first().and_then(|p| access::record_keys(p, relation, &slots))
                .filter(|(_, rhs)| rhs.input.0 < inner.slots.len())
                .map(|(outer, inner)| JoinMethod::RecordHash { outer, inner });
        }
        if methods.nested_loop && catalog.index_scans_enabled() && parents.is_empty()
            && kind == query::JoinKind::Inner && !lateral && on_probes.is_empty() && subtree.is_none()
            && method.is_none() && index_probe.is_none() && probe.is_none()
            && coalesced::probe(catalog, &slots, &mut inner, &conditions)? {
            method = Some(JoinMethod::NestedLoop { probe: None });
            lateral = true;
        }
        if binary && kind == query::JoinKind::Left && parents.is_empty() && index_probe.is_some()
            && !lateral && on_probes.is_empty() && subtree.is_none() && probe.is_none()
        {
            if let Some(search) = coalesced::constant(&early, &conditions) {
                let (index, _) = index_probe.take().unwrap();
                coalesced::indexed::<C>(&mut inner, index, search)?;
                method = Some(JoinMethod::NestedLoop { probe: None });
            }
        }
        if (point_access || projected_key && catalog.index_scans_enabled()) && slots.len() == input_count {
            if let Some((_, slot)) = &index_probe {
                if point_join::probe(catalog, &mut inner, *slot, &conditions, relation)? {
                    index_probe = None;
                    method = Some(JoinMethod::NestedLoop { probe: None });
                    lateral = true;
                }
            }
        }
        if let Some(point_join::Access::Record(request)) = access_path.filter(|_| binary && kind == query::JoinKind::Inner
            && conditions.is_empty() && on_probes.is_empty() && !lateral && subtree.is_none()) {
            if let Some((chosen, correlated)) = request.bind(catalog, &mut root, &slots[0], &mut inner)? {
                conditions.append(filters);
                method = Some(chosen);
                index_probe = None;
                lateral = correlated;
            }
        }
        if let Some(order) = merge_order.take() {
            if kind == query::JoinKind::Inner && on_probes.is_empty() && !lateral && !conditions.is_empty() {
                if let Some(chosen) = merge_group::bind(catalog, &mut root, &slots[0], &projected,
                    &mut inner, &conditions, order)? {
                    method = Some(chosen);
                    index_probe = None;
                }
            }
        }
        if let Some(request) = window.as_deref_mut() {
            if let Some((chosen, correlated)) = request.bind(catalog, &mut root, &slots[0], &mut inner, filters)? {
                method = Some(chosen);
                index_probe = None;
                lateral = correlated;
            }
        }
        let prefix = slots.len();
        let range_rescan = matches!(inner.source, Inner::Table(_))
            && range_size.zip(catalog.work_mem_bytes()).is_some_and(|((rows, payload), limit)|
                scan_cost::fits_buffer(rows, payload, inner.slots.len(), limit));
        let cache_small = small && (range_size.is_none() || range_rescan);
        let joined_input = subtree.is_some();
        let mut build_columns = Vec::new();
        if binary && !parents.is_empty() && !lateral && kind == query::JoinKind::Left
            && matches!(method, Some(JoinMethod::Hash{..})) && conditions.len() == 2
            && matches!(inner.source, Inner::Table(_))
        {
            inner.append_columns(&mut build_columns)?;
        }
        if let Some((child_slots, child_origins)) = subtree {
            slots.extend(child_slots);
            if !anti { origins.extend(child_origins); }
        } else {
            slots.push(inner.slots);
            if !anti { origins.push(inner.origin); }
        }
        let (ids, probes): (Vec<_>, Vec<_>) = on_probes.into_iter().unzip();
        // qualify() prefixes the same preceding tuple that the lateral
        // input sees. Keep local column positions after that prefix.
        let qualified = external.then(|| {
            let mut visible=slots.clone();
            visible[..base].clone_from_slice(preceding);
            visible
        });
        let qualification=qualified.as_deref().unwrap_or(&slots);
        let mut bindings = PhysicalExprBuilder::correlated(parents, qualification).with_scalar_ids(ids);
        // A Cartesian product has no join key. Restrict its independent
        // inner scan once and keep the tests for a low-memory rescan.
        let filtered_product = matches!(access_path, Some(point_join::Access::FilteredProduct))
            && binary && kind == query::JoinKind::Inner && rescan && !first_row
            && !lateral && parents.is_empty() && probes.is_empty() && conditions.is_empty()
            && method.is_none() && probe.is_none() && index_probe.is_none()
            && !filters.is_empty() && filters.iter().all(|p| access::can_prefilter(p, relation))
            && matches!(&inner.source, Inner::Table(table) if catalog.can_prefilter_scan(table)?);
        if filtered_product {
            conditions.append(filters);
        }
        let predicates = conditions.iter().map(|p| bindings.predicate(p)).collect::<Result<Vec<_>, _>>()?;
        if kind == query::JoinKind::Left && methods.hash && !lateral && !first_row && !grouped
            && method.is_none() && probes.is_empty() && parents.is_empty() && slots.len() == 2
            && matches!(&inner.source, Inner::Query(p) if reduce::literal_projection(&p.root)
                || matches!(&p.root, Operator { kind: OperatorKind::ProjectSet { input, .. }, .. }
                    if matches!(**input, Operator { kind: OperatorKind::Distinct { .. }, .. })))
        {
            if let Some((probe, key)) = reduce::subtree_key(&conditions, slots[0].len(), &mut bindings) {
                method = Some(JoinMethod::Hash { outer: vec![probe], inner: key });
            }
        }
        if kind == query::JoinKind::Left && !lateral && !first_row && !grouped
            && method.is_none() && probes.is_empty() && parents.is_empty() && slots.len() == 2
            && conditions.len() == 1 && matches!(&inner.source, Inner::Query(_))
        {
            if let Some(pair) = reduce::subtree_key(&conditions, slots[0].len(), &mut bindings) {
                method = retained_group::choose(catalog, &mut inner.source, group_fields.as_deref(), pair)?;
            }
        }
        // A projected scan reused below a lateral consumer has no
        // useful ordering. Build the independent right relation once.
        if repeated && prefix==1 && base==0 && kind==query::JoinKind::Left && methods.hash
            && !lateral && method.is_none() && probes.is_empty() && parents.is_empty()
            && conditions.len()==1 && matches!(&inner.source,Inner::Query(p)
                if matches!(&p.root,Operator { kind: OperatorKind::Projection{input,..}, .. }
                    if matches!(**input, Operator { kind: OperatorKind::Scan{..}, .. }|Operator { kind: OperatorKind::ScalarApply{..}, .. }))) {
            if let Some((probe,key))=reduce::subtree_key(&conditions,slots[0].len(),&mut bindings){
                // Keep the scalar-subquery projection on the probe side.
                // Its per-row subplans have a higher startup cost.
                let build_left=matches!(&inner.source,Inner::Query(p)
                    if matches!(&p.root,Operator { kind: OperatorKind::Projection{input,..}, .. }
                        if matches!(**input, Operator { kind: OperatorKind::ScalarApply{..}, .. })));
                method=Some(JoinMethod::HashPairs{keys:vec![(probe,key)],build_left,
                    widths:(slots[0].len(),slots[1].len())});
            }
        }
        // A projected outer parameter over OneRow has exactly one
        // tuple per call. Build on that side of a parameterized hash
        // join, including when unmatched rows from both sides survive.
        if parameterized && methods.hash && prefix == base + 1 && !lateral && probes.is_empty()
            && matches!(kind, query::JoinKind::Inner | query::JoinKind::Full)
            && probe.is_none() && index_probe.is_none() && matches!(inner.source, Inner::Table(_))
            && matches!(&root, Operator { kind: OperatorKind::Projection { input, .. }, .. }
                if matches!(input.as_ref(), Operator { kind: OperatorKind::BindOuter { input }, .. } if matches!(**input, Operator { kind: OperatorKind::OneRow, .. })))
        {
            let width=slots[base].len();
            if let Some(pair) = reduce::subtree_key(&conditions, width, &mut bindings) {
                method = Some(JoinMethod::HashPairs {
                    keys:vec![pair], build_left:true, widths:(width,slots[prefix].len()),
                });
            }
        }
        if kind == query::JoinKind::Full && !lateral && probes.is_empty() && method.is_none() {
            if methods.hash && !first_row && parents.is_empty() && base == 0
                && matches!(inner.source, Inner::Table(_)) && slots.len() == prefix + 1
            {
                if let Some((i, _, _)) = access::full_hash_clause(&conditions, prefix) {
                    let width = left_nulls.ok_or(Unsupported)?;
                    method = reduce::subtree_key(&conditions[i..=i], width, &mut bindings)
                        .map(|pair| JoinMethod::HashPairs {
                            keys: vec![pair], build_left: false, widths: (width, slots[prefix].len()),
                        });
                }
            }
            if methods.hash && !first_row && parents.is_empty() && base > 0 && prefix == base+1
                && slots.len() == prefix+1 && matches!(&inner.source, Inner::Query(q) if full_keys::literal(&q.root).is_some())
            {
                if let Some(pair) = reduce::subtree_key(&conditions, slots[base].len(), &mut bindings) {
                    method = Some(JoinMethod::HashPairs {
                        keys: vec![pair], build_left: false, widths: (slots[base].len(), slots[prefix].len()),
                    });
                }
            }
            // Computed projections have no input ordering to exploit. Hash
            // the right keys instead of sorting both complete subqueries.
            if methods.hash && !first_row && parents.is_empty() && slots.len() == 2
                && match &inner.source {
                    Inner::Table(_) => coalesced::computed(&root) || memoize::scalar_field(&root).is_some(),
                    Inner::Query(q) => coalesced::computed(&root) && coalesced::computed(&q.root)
                        || full_keys::singleton(&root) && full_keys::singleton(&q.root),
                }
            {
                if let Some(pair) = reduce::subtree_key(&conditions, slots[0].len(), &mut bindings) {
                    method = Some(JoinMethod::HashPairs {
                        keys: vec![pair], build_left: false, widths: (slots[0].len(), slots[1].len()),
                    });
                }
            }
            if let [query::Predicate::Truth(query::Expr::Boolean(matches))] = conditions.as_slice() {
                method = Some(JoinMethod::ConstantFull { matches: *matches });
            }
        }
        if kind == query::JoinKind::Right && prefix > 1 && base == 0 && parents.is_empty()
            && methods.hash && method.is_none() && !first_row && probes.is_empty() && !lateral
            && !joined_input && matches!(inner.source, Inner::Table(_))
            && matches!(root, Operator { kind: OperatorKind::Join { .. }, .. })
        {
            let widths = (slots[..prefix].iter().map(Vec::len).sum(), slots[prefix].len());
            method = reduce::hash_right_prefix(&conditions, widths, &mut bindings);
        }
        if let Some(width) = left_nulls.filter(|_| methods.merge && catalog.sort_enabled()
            && !first_row && parents.is_empty() && !lateral && probes.is_empty() && method.is_none())
        {
            method = reduce::preserving_merge(&conditions, width, &mut bindings);
            if let Some(chosen) = method.as_mut().filter(|_| ordered_full) {
                sorted_inputs::ordered_full(&mut root, &inner.source, &projected, chosen, conditions.len());
            }
        }
        let width = slots[..prefix].iter().map(Vec::len).sum();
        if fixed_group && kind == query::JoinKind::Inner && !joined_input && !lateral && !anti {
            if let Some(JoinMethod::Hash { outer, inner }) = &method {
                if let [key] = outer.as_slice() {
                    method = Some(JoinMethod::HashPairs {
                        keys: vec![(*key, *inner)], build_left: true,
                        widths: (width, slots[prefix].len()),
                    });
                }
            }
        }
        if methods.merge && !lateral && probes.is_empty() && method.is_none() && !first_row
            && parents.is_empty() && left_nulls.is_none() && !anti
        {
            method = if ordered_extension && prefix == input_count && kind == query::JoinKind::Left {
                sorted_inputs::merge_extension(&inner.source, &conditions, width, &mut bindings)
            } else {
                sorted_inputs::common(&root, &inner.source, &conditions, width, &mut bindings)
            };
            if method.is_some() && catalog.index_scans_enabled() {
                if let Some(expr) = &order_column {
                    sorted_inputs::order_scan(catalog, &mut inner.source, expr)?;
                }
            }
        }
        if (joined_input || pushed) && methods.hash && !first_row && !lateral && probes.is_empty()
            && left_nulls.is_none() && method.is_none() && parents.is_empty()
        {
            method = reduce::subtree_key(&conditions, width, &mut bindings)
                .map(|(outer, inner)| JoinMethod::Hash { outer: vec![outer], inner });
        }
        parameters.extend(bindings.parameter_types());
        let unconditional_left = kind == query::JoinKind::Left && !lateral && probes.is_empty()
            && matches!(conditions.as_slice(), [query::Predicate::Truth(query::Expr::Boolean(true))]);
        let empty = empty || (unconditional_left && matches!(&inner.source, Inner::Query(plan) if reduce::empty_result(&plan.root)));
        if projected_key && lateral && parents.is_empty() && probes.is_empty()
            && kind == query::JoinKind::Left && !joined_input
            && matches!(conditions.as_slice(), [query::Predicate::Truth(query::Expr::Boolean(true))])
        {
            if let Some(expressions) = product::lateral_row(&inner.source,width) {
                root=Operator::draft(OperatorKind::Projection {input:Box::new(root),expressions});
                continue;
            }
        }
        if unconditional_left {
            if let Some(expressions) = reduce::singleton_prefix(&root, &inner.source) {
                root = Operator::draft(OperatorKind::Projection { input: Box::new(outer_node(inner.source)), expressions });
                continue;
            }
            if reduce::empty_result(&root) {
                if let Some(expressions) = reduce::append_constants(&inner.source, width) {
                    root = Operator::draft(OperatorKind::Projection { input: Box::new(root), expressions });
                    continue;
                }
            }
        }
        if kind == query::JoinKind::Inner && !lateral && probes.is_empty() {
            let trailing = if keep_units { None } else { reduce::append_constants(&inner.source, width) };
            let leading = if binary && matches!(inner.source, Inner::Table(_))
                && index_probe.is_none() && probe.is_none() {
                reduce::prepend_constants(&root,slots[prefix].len())
            } else {None};
            if let Some(expressions) = trailing.or(leading) {
                if matches!(inner.source, Inner::Table(_)) { root=outer_node(inner.source); }
                root = Operator::draft(OperatorKind::Projection { input: Box::new(root), expressions });
                if !predicates.is_empty() {
                    root = Operator::draft(OperatorKind::Filter { input: Box::new(root), predicates: physical_expr::ExpressionGroup::predicates(predicates)});
                }
                continue;
            }
        }
        let mut on_probes = if probes.is_empty() {
            Vec::new()
        } else {
            let mut scopes = parents.to_vec();
            scopes.push(qualification);
            build_probes(probes, &scopes, false, catalog, parameters)?
        };
        if bitmap_probes {
            for probe in &mut on_probes {
                bitmap_join::full(catalog, &mut probe.input)?;
            }
        }
        // A non-correlated derived join can require a complete product
        // for every outer row. Reuse its result across unconditional probes.
        let projected_scalar = unconditional_left && matches!(&inner.source, Inner::Query(plan)
            if memoize::scalar_field(&plan.root).is_some());
        let projected_join = preserve_left && matches!(&inner.source, Inner::Query(plan)
            if matches!(&plan.root, Operator { kind: OperatorKind::Projection { input, .. }, .. }
                if matches!(input.as_ref(), Operator { kind: OperatorKind::Join { .. }, .. })));
        // A projected join used as the independent inner relation is
        // materialized once. Reuse its own cross input across the product.
        if projected_join && !lateral && !first_row && rescan && !single_pass_product {
            if let Inner::Query(plan) = &mut inner.source {
                product::reuse_cross_input(&mut plan.root);
            }
        }
        let repeat_append = preserve_left && memoize::constant_append(&inner.source);
        let forwarded = if lateral && parents.is_empty() && prefix >= 2 && catalog.memoize_enabled()
            && method.is_none() && probe.is_none() && index_probe.is_none() && !empty {
            memoize::forwarded(&root, &inner.source, width, &slots[prefix - 1])
                .or_else(|| if rescan { memoize::limited(&inner.source, width) } else { None })
        } else { None };
        // Reopening a small table for every result of a projected
        // index join costs more than buffering it once.
        let buffer_scan = (buffer_scan || small_self && rescan) && method.is_none() && probe.is_none()
            && index_probe.is_none() && matches!(inner.source, Inner::Table(_));
        let filtered_left = binary && kind == query::JoinKind::Left && !early.is_empty()
            && !first_row && !lateral && parents.is_empty() && on_probes.is_empty()
            && method.is_none() && probe.is_none() && index_probe.is_none()
            && matches!(inner.source, Inner::Table(_)) && cache_small;
        // When only a loop is available, compound ON conditions must
        // be rechecked for each preserved row. Reuse the unfiltered
        // inner scan instead of opening it for each comparison.
        let compound_loop = binary && kind == query::JoinKind::Left && early.is_empty()
            && !methods.hash && !methods.merge && methods.nested_loop && on_probes.is_empty()
            && matches!(inner.source, Inner::Table(_)) && conditions.len() > 1
            && right_rows.is_some_and(|rows| rows > 1.0);
        let reusable = filtered_left || buffer_scan || (rescan || covered_driver) && !lateral && left_nulls.is_none() && !anti && !first_row
            && method.is_none() && probe.is_none() && index_probe.is_none() && parents.is_empty()
            && (compound_loop || range_rescan || joined_input || repeat_append || (repeated || projected_join
                || unconditional_left && (projected_scan || matches!(inner.source, Inner::Table(_)))) && (conditions.is_empty() || matches!(conditions.as_slice(),
                [query::Predicate::Truth(query::Expr::Boolean(true))])));
        let local = rescan && repeated && cache_small && method.is_none() && on_probes.is_empty() && !lateral
            && !conditions.is_empty() && matches!(inner.source, Inner::Table(_))
            && conditions.iter().all(|p| product::local_filter(p) == Some(relation.0));
        // A false ON clause produces only the null extension. Avoid
        // instantiating a correlated right plan for every outer tuple.
        if empty && matches!(inner.source, Inner::Query(_)) { lateral = false; }
        let reuse = if let Some(bounded_join::Path::Loop { buffer, .. }) = bounded {
            if buffer { physical_plan::InnerReuse::Materialize } else { physical_plan::InnerReuse::Scan }
        } else if let Some(column) = series_key {
            let slot = InputSlot(slots[0].iter().position(|&id| id == column).ok_or(Unsupported)?);
            lateral = true;
            physical_plan::InnerReuse::MemoizeBinary { first: slot, second: None }
        } else if let Some(column) = cache_key.filter(|_| lateral && !external) {
            let slot = InputSlot(slots[base].iter().position(|&id| id == column).ok_or(Unsupported)?);
            if base > 0 {
                physical_plan::InnerReuse::MemoizeBinary { first: slot, second: None }
            } else {
                physical_plan::InnerReuse::Memoize { slot, column }
            }
        } else if let Some(strategy) = forwarded {
            strategy
        } else if empty {
            physical_plan::InnerReuse::Empty
        } else if local || filtered_product {
            physical_plan::InnerReuse::Filtered { outer_width: width }
        } else if filtered_scan || single_driver && prefix == 1
            || trailing_product && matches!(early.as_slice(), [query::Predicate::NullTest { negated: false, .. }]) {
            physical_plan::InnerReuse::Scan
        } else if projected_scalar && rescan || bitmap_anti || reusable || method.is_none() && (pushed || (!on_probes.is_empty() && !lateral && left_nulls.is_none()
            && probe.is_none() && index_probe.is_none()) || (cache_small && rescan) || (grouped && !lateral && !anti && !nullable_prefix
            && matches!(inner.source, Inner::Table(_)) && probe.is_none() && index_probe.is_none()
            && (conditions.is_empty() || matches!(conditions.as_slice(),
                [query::Predicate::Truth(query::Expr::Boolean(true))])))) {
            physical_plan::InnerReuse::Materialize
        } else {
            physical_plan::InnerReuse::Scan
        };
        let predicates = if unconditional_left && matches!(inner.source, Inner::Table(_)) {
            Vec::new()
        } else { predicates };
        // A qualification local to a joined input must see the complete
        // row, including its null extension. Apply it before buffering.
        let predicates = if kind == query::JoinKind::Inner && joined_input
            && method.is_none() && !lateral && on_probes.is_empty() && parents.is_empty()
            && reuse == physical_plan::InnerReuse::Materialize
            && !predicates.is_empty() && conditions.iter().all(query::Predicate::is_immutable)
        {
            product::filter_buffer(&mut inner.source, width, predicates)
        } else { predicates };
        if reuse == physical_plan::InnerReuse::Empty && joined_input {
            if let Inner::Query(plan) = &mut inner.source {
                // Keep the bound layout for null extension but discard both
                // branches of a subtree that the loop cannot enter.
                let predicates = super::false_gate();
                catalog.observe_empty_join(&predicates[0], &plan.root, None);
                plan.root = Operator::draft(OperatorKind::Filter {
                    input: Box::new(Operator::draft(OperatorKind::OneRow)),
                    predicates,
                });
            }
        }
        if binary && parents.is_empty() && !lateral && left_nulls.is_none() && on_probes.is_empty()
            && reuse == physical_plan::InnerReuse::Scan && index_probe.is_none() && probe.is_none()
            && matches!(method, None | Some(JoinMethod::NestedLoop { probe: None }))
        {
            if let Inner::Table(table) = &inner.source {
                method = reduce::partition_loop(catalog, table, &conditions, &slots[0])?;
            }
        }
        let condition = physical_plan::JoinCondition {
            reuse,
            on_probes, predicates: physical_expr::ExpressionGroup::predicates(predicates), output, left_nulls, lateral,
            parent_width: parents.iter().flat_map(|scope| scope.iter()).map(Vec::len).sum::<usize>()
                + if external { preceding.iter().map(Vec::len).sum() } else {0},
        };
        if binary && methods.hash && !first_row && !parents.is_empty()
            && method.is_none() && probe.is_none() && index_probe.is_none()
            && matches!(inner.source, Inner::Table(_))
        {
            method = lateral_join::qualify::parameterized_hash(&condition, width);
        }
        root = match (inner.source, index_probe) {
            (Inner::Table(table), Some((index, outer_slot))) =>
                Operator::draft(OperatorKind::IndexNestedLoopJoin(physical_plan::IndexNestedLoopJoin {
                    outer: Box::new(root), inner: IndexProbe { table, index }, outer_slot, condition, suffix: None,
                })),
            (inner, _) => Operator::draft(OperatorKind::Join {
                outer: Box::new(root), inner, condition,
                method: method.unwrap_or(JoinMethod::NestedLoop { probe }),
            }),
        };
        if binary && parents.is_empty() && kind == query::JoinKind::Inner && methods.hash
            && !first_row && !lateral && !grouped && catalog.index_scans_enabled() {
            lateral_join::probe_hash::apply(catalog, &mut root, &slots, &inner.columns, filters)?;
        }
        if let Some(keys) = numeric_pair {
            memoize::cache_pair(&mut root, &slots, &inner.columns, keys, catalog)?;
        }
        if let Some(lookup) = &projected_lookup {
            unmatched = lookup.apply(&mut root, &slots, filters).is_some();
        }
        if let Some(right) = group_scan.filter(|_| unconditional_left) {
            grouping::lift_optional(&mut root, width, right);
        }
        if !parents.is_empty() {
            if !build_columns.is_empty() {
                lateral_join::qualify::build_filter(&mut root,width,build_columns);
            }
            root = product::gate_parameter(root);
        } else if binary && lateral && kind == query::JoinKind::Left && !first_row {
            if let Some(groups) = lateral_groups {
                groups.apply(catalog, &mut root, &slots[0], &early)?;
            }
            if let Some(widths) = partition_widths {
                if methods.partitionwise && methods.nested_loop && catalog.index_scans_enabled() {
                    lateral_join::partitions::chain(catalog, &mut root, &slots[0], widths)?;
                }
                lateral_join::qualify::partition_filter(catalog, &mut root, width, widths)?;
            }
            if let Some(keys) = driver_keys {
                lateral_join::qualify::driver_filter(&mut root,width,&keys);
            } else if methods.hash {
                lateral_join::qualify::pull_key(&mut root,width);
            }
        }
        if binary && lateral && parents.is_empty() && kind == query::JoinKind::Inner {
            lateral_join::sample(&mut root, &slots, sample_cache);
        }
        if binary && kind == query::JoinKind::Full && methods.hash && parents.is_empty() && !first_row
            && conditions.iter().all(query::Predicate::is_immutable)
        {
            full_keys::hash(&mut root, width, slots[prefix].len());
        } else if binary && kind == query::JoinKind::Left && methods.merge && !methods.hash
            && !methods.nested_loop && parents.is_empty() && !first_row && !joined_input
            && conditions.iter().all(query::Predicate::is_immutable)
        {
            full_keys::merge_right(&mut root, width, &slots[prefix], &inner.columns);
        }
        if let Some(test) = startup_product.take() {
            root = product::gate_right(root, &mut projected, slots[prefix].len(), test, filters);
        }
        if chain && prefix == input_count {
            probe_chain::bind(catalog, &mut root, &slots, prefix, &conditions, &inner.columns)?;
        }
        if binary && joined_input && kind == query::JoinKind::Left && parents.is_empty()
            && conditions.iter().all(query::Predicate::is_immutable)
        {
            full_keys::restrict_group(&mut root);
            full_keys::restrict_preserved(&mut root, &slots);
        }
        if let Some(request) = derived.filter(|_| binary) {
            request.apply(catalog, &mut root, &slots[0])?;
        }
        if let Some(point_join::Access::NestedKey { column, value }) =
            access_path.filter(|_| binary && parents.is_empty() && catalog.index_scans_enabled())
        {
            point_join::restrict_nested(catalog, &mut root, column, value)?;
        }
        if let Some(path) = reverse.filter(|_| binary && early.len() == 1) {
            path.apply(catalog, &mut root, &slots, std::mem::take(&mut projected), filters)?;
        }
        if let Some(request) = single.filter(|_| binary) {
            request.apply(catalog, &mut root, std::mem::take(&mut projected), filters)?;
        }
        if function_right && prefix == 1 {
            root = values_join::preserve_constant(root, std::mem::take(&mut projected));
        }
        if unmatched {
            let rhs = null_columns.ok_or(Unsupported)?;
            root = Operator::draft(OperatorKind::Projection {
                input: Box::new(root), expressions: reduce::null_extend(width, rhs),
            });
        }
        if matches!(bounded, Some(bounded_join::Path::Loop { reverse: true, .. })) {
            root = bounded_join::drive_right(root, slots[0].len(), slots[1].len());
        }
        if reverse_first && slots.len() == 2 {
            root = product::buffer_left(root, slots[0].len(), slots[1].len());
        }
        if anti {
            slots.truncate(prefix);
        }
    }
    if let Some(driver) = driver {
        driver.apply(&mut root);
    } else if inject {
        lateral_join::inject(&mut root, &slots, middle_columns);
    } else if buffered {
        lateral_join::append::buffer(&mut root, &slots, middle_columns);
    } else if base > 0 && !first_row {
        lateral_join::append::nested(&mut root, &slots[base..]);
    }
    if let Some(request) = movable {
        request.apply(catalog, &mut root, &slots)?;
    }
    slots.drain(..base);
    Ok((root, slots, origins))
}

fn probe_kind<C: PlanCatalog>(
    kind: query::SubqueryKind,
    output: sql_types::RowLayout,
    catalog: &C,
) -> Result<physical_plan::ProbeKind, C::Error> {
    let describe = catalog.retain_probe_layouts();
    use physical_plan::ProbeKind;
    Ok(match kind {
        query::SubqueryKind::Scalar if output.len() > 1 =>
            ProbeKind::Row(output.columns().iter().map(|c| c.sql_type.clone()).collect()),
        query::SubqueryKind::Scalar => {
            use physical_plan::ScalarOutput;
            ProbeKind::Scalar(if describe { ScalarOutput::Layout(output) } else { ScalarOutput::Unspecified })
        }
        query::SubqueryKind::Array => {
            let element = output.column(0).ok_or(Unsupported)?.sql_type.clone();
            let result = catalog.array_subquery_type(&element)?;
            ProbeKind::Array { element, result }
        }
        query::SubqueryKind::Set => ProbeKind::Exists(describe.then_some(output)),
    })
}

// ScalarApply owns its constants for one invocation. References two or
// more levels up are fixed for that invocation, even though they must be
// rebound on the next rescan of the enclosing LATERAL query.
fn fixed_for_scan(probe: &crate::RowProbe<'_>) -> bool {
    fn current_row(expr: &query::Expr) -> bool {
        matches!(expr, query::Expr::OuterColumn { levels: 1, .. }
            | query::Expr::OuterOutput { .. } | query::Expr::Subquery { .. })
            || expr.any_child(current_row)
    }
    let eligible = match probe.kind {
        query::SubqueryKind::Scalar => matches!(probe.input, LogicalPlan::OneRow),
        query::SubqueryKind::Array => {
            (matches!(probe.input, LogicalPlan::OneRow)
                || matches!(&probe.input, LogicalPlan::Scan { table, lock: None, .. }
                    if table.sampling.is_none()))
                && probe.target.expression.is_immutable()
                && probe.predicates.iter().all(query::Predicate::is_immutable)
        }
        _ => false,
    };
    eligible && probe.children.is_empty() && probe.order.is_empty()
        && !current_row(&probe.target.expression)
        && !probe.predicates.iter().any(|p| p.any_child(current_row))
}

// A window over a single scan preserves its input cardinality. Hashing
// the two projected keys avoids replaying those rows for every outer row
// without indexing the potentially much larger output of a product.
fn window_over_scan<T, I>(mut node: &Operator<T, I>) -> bool {
    let mut window = false;
    loop {
        match node {
            physical_plan::Operator { kind: OperatorKind::Projection { input, .. }, .. } | physical_plan::Operator { kind: OperatorKind::Filter { input, .. }, .. } | physical_plan::Operator { kind: OperatorKind::Sort { input, window_order: true, .. }, .. } =>
                node = input,
            physical_plan::Operator { kind: OperatorKind::WindowRows { input, .. }, .. } | physical_plan::Operator { kind: OperatorKind::WindowAggregates { input, .. }, .. } => {
                window = true;
                node = input;
            }
            physical_plan::Operator { kind: OperatorKind::Scan { .. }, .. } => return window,
            _ => return false,
        }
    }
}

// A quantified WHERE test may scan the inner relation for every driver
// row. Evaluate cheap, non-throwing local restrictions first. Keep the
// original evaluation order if either side can have visible side effects.
fn quantified_driver_filter(
    test: &crate::SubqueryTest,
    inner: &[query::Predicate],
    filters: &[query::Predicate],
) -> bool {
    use query::{ColumnRef, Expr, Predicate};
    let crate::SubqueryTest::Quantified { left, right, operator, .. } = test else {
        return false;
    };
    let atom = |e: &Expr| match e {
        Expr::Column(ColumnRef::Column(v)) => v.relation.0 == 0
            && !v.generated && v.catalog_id().is_some() && v.column_type.sql_type.is_signed_integer(),
        Expr::SignedInteger { .. } => true,
        _ => false,
    };
    !filters.is_empty() && operator.is_immutable() && left.is_immutable() && right.is_immutable()
        && inner.iter().all(Predicate::is_immutable)
        && filters.iter().all(|p| matches!(p,
            Predicate::Compare { operator, left, right, .. }
                if access::key_comparison(*operator).is_some() && atom(left) && atom(right)))
}

fn build_probes<C: PlanCatalog>(
    probes: Vec<crate::ScalarProbe<'_>>,
    parents: &[&[Vec<u64>]],
    cached_probes: bool,
    catalog: &mut C,
    parameters: &mut std::collections::BTreeMap<usize, sql_types::SqlType>,
) -> Result<Vec<physical_plan::ScalarProbe<C::Table, C::Index>>, C::Error> {
    use physical_plan::{ProbeKind, ProbeScope};
    let width: usize = parents.iter().flat_map(|scope| scope.iter()).map(Vec::len).sum();
    let mut plans = Vec::with_capacity(probes.len());
    for probe in probes {
        let mut probe = match probe {
            crate::ScalarProbe::Rows(row) => *row,
            crate::ScalarProbe::RowTest{input,test,correlated}=>{
                let (plan,_) = PhysicalPlanBuilder::new(catalog, false)
                    .build_block(*input, if correlated { parents } else { &[] })?;
                parameters.extend(plan.parameter_types);
                let output=vec![0;plan.plan.output.len()];
                let (local,ancestors)=parents.split_last().ok_or(Unsupported)?;
                let mut bindings=PhysicalExprBuilder::correlated(ancestors,local);
                let (_,physical_plan::SubqueryTest::Quantified{comparison,any,..})=
                    bindings.subquery(&output,&[],&test)? else {return Err(Unsupported.into())};
                parameters.extend(bindings.parameter_types());
                // A direct scan projection can be read ahead without
                // running volatile expressions. Always evaluate the
                // comparison itself against the current outer row.
                let materialize = !correlated && match &plan.plan.root {
                    Operator { kind: OperatorKind::Projection { input, .. }, .. } if matches!(&**input, Operator { kind: OperatorKind::OneRow, .. }) => true,
                    Operator { kind: OperatorKind::Projection { input, expressions: physical_plan::Projection::Expressions { items, .. } }, .. }
                        if matches!(&**input, Operator { kind: OperatorKind::Scan { .. }, .. }) =>
                            items.iter().all(|p| matches!(p, physical_plan::ProjectionItem::Forward(_))),
                    _ => false,
                };
                let kind = ProbeKind::RowTest {
                    comparison, any, materialize,
                    output: catalog.retain_probe_layouts().then(|| Box::new(plan.plan.output)),
                };
                plans.push(physical_plan::ScalarProbe { input: plan.plan.root, kind, scope: ProbeScope::Row });
                continue;
            }
            crate::ScalarProbe::Query { kind, input, independent } => {
                let scopes = if independent { &[][..] } else { parents };
                let (plan, _) = PhysicalPlanBuilder::new(catalog, false).build_block(*input, scopes)?;
                parameters.extend(plan.parameter_types);
                let kind = probe_kind(kind, plan.plan.output, catalog)?;
                let scope = if independent { ProbeScope::Statement } else { ProbeScope::Row };
                plans.push(physical_plan::ScalarProbe { input: plan.plan.root, kind, scope });
                continue;
            }
        };
        let scope = if probe.independent {
            ProbeScope::Statement
        } else if cached_probes && parents.len() > 1 && fixed_for_scan(&probe) {
            ProbeScope::Scan
        } else {
            ProbeScope::Row
        };
        let scalar_key = parameterized::scalar_key(catalog, &probe);
        let policy = match &mut probe.input {
            LogicalPlan::Scan { lock, .. } => lock.take(),
            _ => None,
        };
        let cover_array = probe.kind == query::SubqueryKind::Array
            && values_join::prefer_covering(catalog, &probe)?;
        let (mut input, slots, origins) = join_inputs(probe.input, parents, &mut Vec::new(), catalog, parameters)?;
        if probe.kind == query::SubqueryKind::Set && !parents.is_empty()
            && probe.predicates.is_empty() && catalog.join_methods().nested_loop {
            product::first_match(&mut input);
        }
        let lock = if let Some(policy) = policy {
            // BindOuter prefixes the candidate's physical key with the parent row.
            Some(scan_lock(policy, &origins[0], &slots[0], width)?)
        } else {
            None
        };
        let (ids, children): (Vec<_>, Vec<_>) = probe.children.into_iter().unzip();
        let mut child = PhysicalExprBuilder::correlated(parents, &slots).with_scalar_ids(ids);
        if let Some(id) = scalar_key {
            parameterized::bind_scalar(catalog, id, &mut input, &child, width, &probe.predicates)?;
        }
        // Only ScalarApply has the indexed lookup cache. ON, functions
        // and post-aggregate probes evaluate their full input directly.
        if cached_probes && !probe.distinct && lock.is_none() && probe.kind == query::SubqueryKind::Scalar && probe.limit.count != Some(0) && probe.limit.offset == 0
            && children.is_empty() && probe.order.is_empty() && matches!(input, Operator { kind: OperatorKind::Scan { .. }, .. })
        {
            if let Some(kind) = child.integer_lookup(&probe.predicates, &probe.target.expression, width, probe.limit.count == Some(1)) {
                parameters.extend(child.parameter_types());
                plans.push(physical_plan::ScalarProbe { input, kind, scope: ProbeScope::Row });
                continue;
            }
        }
        if cached_probes && probe.kind == query::SubqueryKind::Set && children.is_empty()
            && probe.limit.count != Some(0) && probe.limit.offset == 0 && probe.order.is_empty() && matches!(input, Operator { kind: OperatorKind::Scan { .. }, .. })
        {
            if let Some((outer, inner)) = child.integer_correlation(&probe.predicates, width) {
                plans.push(physical_plan::ScalarProbe {
                    input, kind: ProbeKind::IntegerExists { outer, inner, strategy: physical_plan::ExistsStrategy::HashInner }, scope: ProbeScope::Row,
                });
                continue;
            }
        }
        let mut root = if parents.is_empty() {
            input
        } else {
            Operator::draft(OperatorKind::BindOuter { input: Box::new(input) })
        };
        if !children.is_empty() {
            let mut scopes = parents.to_vec();
            scopes.push(&slots);
            let nested = build_probes(children, &scopes, true, catalog, parameters)?;
            lateral_membership::constrain_equal_keys(&mut probe.predicates, &nested);
            root = Operator::draft(OperatorKind::ScalarApply { outer: Box::new(root), probes: nested });
        }
        let mut projection = ProjectionSpec {
            projection: vec![probe.target], filter: probe.predicates, order: probe.order, lock,
            distinct: probe.distinct,
            ..Default::default()
        };
        projection.resolve_aggregates(catalog)?;
        if cover_array && probe.limit.count.is_none()
            && probe.limit.offset == 0 && !probe.distinct {
            values_join::cover_array(catalog, &mut root, &projection, &mut child, width)?;
        }
        let endpoint = if probe.kind == query::SubqueryKind::Scalar && probe.limit.count.is_none()
            && probe.limit.offset == 0 && projection.order.is_empty() {
            extrema::correlated(&mut projection, &mut root, &mut child, width, catalog)?
        } else { None };
        let plan = match endpoint {
            Some(plan) => plan,
            None => builder::project_query(projection, child, root, probe.limit)?,
        };
        parameters.extend(plan.parameter_types);
        let kind = probe_kind(probe.kind, plan.plan.output, catalog)?;
        plans.push(physical_plan::ScalarProbe { input: plan.plan.root, kind, scope });
    }
    Ok(plans)
}

fn take_lock(node: &mut LogicalPlan<'_>) -> Option<(Vec<RelationIndex>, query::QueryLock)> {
    match node {
        LogicalPlan::Scan { lock, .. } => lock.take().map(|policy| (vec![RelationIndex(0)], policy)),
        LogicalPlan::Join { lock, .. } => lock.take(),
        _ => None,
    }
}

fn bind_lock(
    spec: &mut ProjectionSpec<'_>,
    target: Option<(Vec<RelationIndex>, query::QueryLock)>,
    origins: &[ColumnOrigin],
    slots: &[Vec<u64>],
) -> Result<(), Unsupported> {
    let Some((targets, policy)) = target else { return Ok(()) };
    let mut marks = Vec::with_capacity(targets.len());
    for RelationIndex(index) in targets {
        let origin = origins.get(index).ok_or(Unsupported)?;
        let base = slots[..index].iter().map(Vec::len).sum::<usize>();
        let source = if index == 0 {
            LockSource::Base
        } else {
            LockSource::Inner(slots.len() - 1 - index)
        };
        marks.push(lock_input(source, origin, slots.get(index).ok_or(Unsupported)?, base)?);
    }
    spec.lock = Some((marks, lock_policy(policy)?));
    Ok(())
}

fn scan_lock(policy: query::QueryLock, origin: &ColumnOrigin, slots: &[u64], prefix: usize)
    -> Result<(Vec<LockInput>, LockPolicy), Unsupported>
{
    let key = lock_input(LockSource::Base, origin, slots, prefix)?;
    Ok((vec![key], lock_policy(policy)?))
}

fn lock_input(
    source: LockSource, origin: &ColumnOrigin, slots: &[u64], prefix: usize,
) -> Result<LockInput, Unsupported> {
    if origin.row_key.is_empty() { return Err(Unsupported); }
    let components = origin.row_key.iter().map(|(id, ty)| {
        let slot = slots.iter().position(|candidate| candidate == id).ok_or(Unsupported)?;
        Ok((prefix + slot, ty.clone()))
    }).collect::<Result<_, Unsupported>>()?;
    Ok(LockInput { source, components })
}

fn lock_policy(policy: query::QueryLock) -> Result<LockPolicy, Unsupported> {
    use query::QueryLock;
    Ok(match policy {
        QueryLock::Share => LockPolicy::Share,
        QueryLock::ShareNoWait => LockPolicy::ShareNoWait,
        QueryLock::ShareSkipLocked => LockPolicy::ShareSkipLocked,
        QueryLock::NoKeyUpdate => LockPolicy::NoKeyUpdate,
        QueryLock::NoKeyUpdateNoWait => LockPolicy::NoKeyUpdateNoWait,
        QueryLock::NoKeyUpdateSkipLocked => LockPolicy::NoKeyUpdateSkipLocked,
        QueryLock::KeyShare => LockPolicy::KeyShare,
        QueryLock::KeyShareNoWait => LockPolicy::KeyShareNoWait,
        QueryLock::KeyShareSkipLocked => LockPolicy::KeyShareSkipLocked,
        QueryLock::DefaultWait => LockPolicy::Wait,
        QueryLock::WaitMicros(0) => LockPolicy::NoWait,
        QueryLock::SkipLocked => LockPolicy::SkipLocked,
        _ => return Err(Unsupported),
    })
}

// Catalog-dependent eligibility belongs here, before expression binding loses
// access to the declared fields of a named composite.
fn hashable_records<C: PlanCatalog>(
    catalog: &C,
    types: impl Iterator<Item = sql_types::Oid>,
) -> Result<bool, C::Error> {
    let mut found = false;
    for oid in types {
        if !catalog.hashable_record(oid)? {
            return Ok(false);
        }
        found = true;
    }
    Ok(found)
}

/// Build an executable tree while choosing access paths against the authorized
/// catalog. Each nested input supplies its own enclosing row layouts.
pub(super) struct PhysicalPlanBuilder<'a, C> {
    catalog: &'a mut C,
    parallel: bool,
    // A runtime LIMIT is bound by Page outside this query block.
    page_limited: bool,
}

impl<'a, C: PlanCatalog> PhysicalPlanBuilder<'a, C> {
    pub(super) fn new(catalog: &'a mut C, parallel: bool) -> Self {
        Self { catalog, parallel, page_limited: false }
    }

    /// Root-only rewrites run after the block and all correlated inputs are bound.
    pub(super) fn build_tree<'sql>(
        &mut self,
        node: LogicalPlan<'sql>,
    ) -> Result<PlannedQuery<'sql, C::Table, C::Index>, C::Error> {
        let grouping = if !self.parallel && self.catalog.partition_aggregation_enabled() {
            partition::grouping::Request::capture(&node, self.catalog)?
        } else {
            None
        };
        let mut result = self.build_block(node, &[])?;
        if let Some(grouping) = grouping {
            grouping.apply(&mut result.0.plan.root, self.catalog)?;
        }
        let replaced_aggregate = retained_group::replace_empty(&mut result.0.plan);
        if !self.parallel {
            partition::rewrite(&mut result.0.plan.root, self.catalog)?;
            parallel::collections(&mut result.0.plan.root, self.catalog)?;
            parallel::ordered_scan(&mut result.0.plan.root, self.catalog)?;
        }
        if !self.catalog.join_methods().materialize {
            materialize::disable(&mut result.0.plan.root);
        }
        self.catalog.observe_root(replaced_aggregate);
        Ok(result)
    }

    fn build_block<'sql>(
        &mut self,
        node: LogicalPlan<'sql>,
        parents: &[&[Vec<u64>]],
    ) -> Result<PlannedQuery<'sql, C::Table, C::Index>, C::Error> {
        // Nested CTE definitions can exhaust a client thread's stack even
        // within the SQL query depth limit. Grow only at block boundaries.
        stacker::maybe_grow(512 * 1024, 2 * 1024 * 1024, || {
            self.build_input(node, parents, false, false)
        })
    }

    fn build_wrapped_query<'sql>(
        &mut self,
        node: LogicalPlan<'sql>,
        parents: &[&[Vec<u64>]],
    ) -> Result<PlannedQuery<'sql, C::Table, C::Index>, C::Error> {
        let catalog = &mut *self.catalog;
        let parallel = self.parallel;
        if let LogicalPlan::Recursive { anchor, joined, distinct, filter, projection, traversal } = node {
            let crate::RecursiveAnchor { input, work } = *anchor;
            let (mut seed, origins) = PhysicalPlanBuilder::new(catalog, false).build_block(input, parents)?;
            seed.plan.root.output = std::sync::Arc::new(seed.plan.output.clone());
            let mut local = vec![(1..=projection.len() as u64).collect()];
            let joined = if let Some((position, relation)) = joined {
                let table = catalog.take_table(&relation, &[])?;
                if !table.ordinary { return Err(Unsupported.into()); }
                catalog.require_base(&table.handle)?;
                local.insert(position, table.slots);
                Some((position, table.handle))
            } else { None };
            // Probe an ordered map on the fixed relation when each level
            // supplies signed equality keys. Recheck all original predicates.
            let lookup = joined.as_ref().and_then(|(position, _)| {
                if !catalog.join_methods().merge { return None; }
                filter.iter().find_map(|test| {
                    let query::Predicate::Compare { operator, left: query::Expr::Column(query::ColumnRef::Column(l)),
                        right: query::Expr::Column(query::ColumnRef::Column(r)), .. } = test else { return None };
                    if access::key_comparison(*operator) != Some(sql_types::postgres::Comparison::Eq)
                        || l.relation == r.relation || !l.column_type.sql_type.is_signed_integer()
                        || !r.column_type.sql_type.is_signed_integer() { return None; }
                    let (base, work) = if l.relation.0 == *position { (l, r) } else { (r, l) };
                    let id = base.catalog_id()?.0;
                    let base_slot = local[*position].iter().position(|n| *n == id)?;
                    let work_slot = match work.identity {
                        query::ColumnIdentity::Output(i) => i.0,
                        query::ColumnIdentity::Catalog(i) => i.0.checked_sub(1)? as usize,
                        _ => return None,
                    };
                    (work_slot < projection.len()).then_some((base_slot, work_slot))
                })
            });
            let mut bindings = PhysicalExprBuilder::correlated(parents, &local);
            let predicates = filter.iter().map(|p| bindings.predicate(p)).collect::<Result<_, _>>()?;
            let expressions: Vec<_> = projection.iter().map(|p| bindings.expression(&p.expression))
                .collect::<Result<_, _>>()?;
            seed.parameter_types.extend(bindings.parameter_types());
            let traversal = if let Some((spec, targets)) = traversal {
                use physical_expr::traversal::{Traversal, TraversalKey, Cycle};
                let mut state = Traversal::default();
                let width = projection.len();
                let key = |slots: Vec<usize>, breadth| -> Result<_, Unsupported> {
                    let fields = slots.iter().map(|&i| {
                        let t = targets.get(i).ok_or(Unsupported)?;
                        Ok((String::from_utf8_lossy(&t.display_name).into_owned(), t.sql_type.clone().ok_or(Unsupported)?))
                    }).collect::<Result<Vec<_>, Unsupported>>()?;
                    TraversalKey::new(slots, fields, breadth).ok_or(Unsupported)
                };
                if let Some((slots, breadth)) = spec.search {
                    state.search = Some((key(slots, breadth)?, breadth));
                }
                if let Some((slots, [on, off])) = spec.cycle {
                    let flag = |e: &query::Expr| -> Result<_, Unsupported> {
                        PhysicalExprBuilder::new(&[]).fold_constant(e, &[]).ok_or(Unsupported)
                    };
                    state.cycle = Some(Cycle { key: key(slots, false)?, marked: flag(&on)?, unmarked: flag(&off)? });
                }
                let mut columns = seed.plan.output.columns().to_vec();
                for column in targets.into_iter().skip(width) {
                    columns.push(sql_types::ColumnDesc::new(column.sql_type.clone().ok_or(Unsupported)?, true));
                    seed.output_columns.push(column);
                }
                seed.plan.output = sql_types::RowLayout::new(columns);
                Some(Box::new(state))
            } else { None };
            if let Some(key) = expressions.first() {
                catalog.observe_work_table(key, &work, &seed.output_columns);
            }
            seed.plan.root = Operator::draft(OperatorKind::Recursive {
                lookup,
                traversal,
                joined,
                input: Box::new(seed.plan.root),
                parent_width: parents.iter().flat_map(|scope| scope.iter()).map(Vec::len).sum(),
                distinct, predicates, expressions,
            });
            seed.plan.root.output = std::sync::Arc::new(seed.plan.output.clone());
            return Ok((seed, origins));
        }
        if let LogicalPlan::Page { input, limit } = node {
            use physical_plan::RowBound;
            use query::{BoundParameter, Expr};
            let order = match input.as_ref() {
                LogicalPlan::Order { keys, .. } if limit.with_ties => Some(keys.clone()),
                _ => None,
            };
            let mut child = PhysicalPlanBuilder::new(catalog, parallel);
            child.page_limited = limit.count.is_some();
            let (mut plan, origins) = child.build_block(*input, parents)?;
            let mut lower_bound = |value: query::LimitValue| -> Result<RowBound, C::Error> {
                let (slot, ty) = match value.expression {
                    Expr::SignedInteger { value, .. } if value >= 0 =>
                        return Ok(RowBound::Constant(value as u64)),
                    Expr::UnsignedInteger { value, .. } => return Ok(RowBound::Constant(value)),
                    Expr::Parameter(BoundParameter::Prepare { index, sql_type }) =>
                        (index, sql_type.unwrap_or_else(|| sql_types::Oid::INT8.sql_type())),
                    Expr::Parameter(BoundParameter::Value { index, parameter_type }) => (index, parameter_type),
                    expr => {
                        let mut bindings = PhysicalExprBuilder::correlated(parents, &[]);
                        let bound = bindings.expression(&expr)?;
                        for (index, ty) in bindings.parameter_types() {
                            if plan.parameter_types.insert(index, ty.clone()).is_some_and(|prev| prev != ty) {
                                return Err(Unsupported.into());
                            }
                        }
                        return Ok(RowBound::Expression(bound));
                    }
                };
                if !ty.is_signed_integer()
                    || plan.parameter_types.insert(slot, ty.clone()).is_some_and(|prev| prev != ty)
                {
                    return Err(Unsupported.into());
                }
                Ok(RowBound::Parameter(slot))
            };
            let count = limit.count.map(&mut lower_bound).transpose()?.unwrap_or(RowBound::Constant(u64::MAX));
            let offset = limit.offset.map(lower_bound).transpose()?;
            let mut target = &mut plan.plan.root;
            let ties = if let Some(order) = order {
                // Page compares its own input rows. A projection or ProjectSet
                // can reorder slots even when it preserves a subquery's order.
                let projected = order.iter().map(|key| {
                    let slot = crate::key_output(&plan.output_columns, &key.expression)?;
                    Some(physical_plan::SortKey {
                        comparison: key.comparison, slot: InputSlot(slot),
                        descending: key.descending, nulls_first: key.nulls_first,
                    })
                }).collect::<Option<Vec<_>>>();
                if let Some(keys) = projected {
                    Some((std::sync::Arc::new(plan.plan.output.clone()), keys))
                } else {
                    // Keep hidden ORDER BY columns until the peer group ends.
                    // A presorted path may have elided the explicit Sort.
                    if matches!(target, Operator { kind: OperatorKind::Projection { expressions: physical_plan::Projection::Prefix(_), .. }, .. }) {
                        let Operator { kind: OperatorKind::Projection { input, .. }, .. } = target else { unreachable!() };
                        target = input;
                    }
                    let ordered = match &*target {
                        Operator { kind: OperatorKind::LockRows { input, .. }, .. } => &**input,
                        Operator { kind: OperatorKind::ProjectSet { input, .. }, .. } | Operator { kind: OperatorKind::Projection { input, .. }, .. }
                            if matches!(**input, Operator { kind: OperatorKind::Sort { .. }, .. }) => &**input,
                        node => node,
                    };
                    if let Some((layout, mut keys)) = plan.hidden_order.take() {
                        if keys.len() < order.len() {
                            return Err(Unsupported.into());
                        }
                        keys.truncate(order.len());
                        Some((layout, keys))
                    } else {
                        let Operator { kind: OperatorKind::Sort { keys, input_layout, .. }, .. } = ordered else { return Err(Unsupported.into()) };
                        Some((input_layout.clone(), keys.get(..order.len()).ok_or(Unsupported)?.to_vec()))
                    }
                }
            } else { None };
            let input = Box::new(std::mem::replace(target, Operator::draft(OperatorKind::OneRow)));
            *target = Operator::draft(OperatorKind::Page { input, count, offset, ties });
            return Ok((plan, origins));
        }
        Err(Unsupported.into())
    }

    fn build_input<'sql>(
        &mut self,
        mut node: LogicalPlan<'sql>,
        parents: &[&[Vec<u64>]],
        set_member: bool,
        first_row: bool,
    ) -> Result<PlannedQuery<'sql, C::Table, C::Index>, C::Error> {
        if matches!(node, LogicalPlan::Recursive { .. } | LogicalPlan::Page { .. }) {
            return self.build_wrapped_query(node, parents);
        }
        let catalog = &mut *self.catalog;
        let parallel = self.parallel;
        let mut block = super::Block::split(node, catalog.hash_aggregation_enabled())?;
        super::join::reorder(catalog, &mut block)?;
        let limit = block.limit;
        node = block.input;
        let mut spec = ProjectionSpec {
            set_member, order: block.order, distinct: block.distinct, hash_distinct: block.hash_distinct,
            requested_order: block.requested_order, distinct_on: block.distinct_on,
            projection: block.projection, final_outputs: block.final_outputs,
            group_sets: block.group_sets, group_keys: block.group_keys, having: block.having,
            ..Default::default()
        };
        let mut group_width = None;
        if let LogicalPlan::ScalarApply { probes, .. } = &mut node {
            group_width = spec.bind_group_parameters(probes)?;
        }
        spec.resolve_aggregates(catalog)?;
        spec.hash_group = catalog.hash_aggregation_enabled()
            && (matches!(node, LogicalPlan::Join { .. }) && (!spec.order.is_empty() || !catalog.sort_enabled())
                || (matches!(node, LogicalPlan::Scan { .. }) && !catalog.sort_enabled()
                    && spec.group_sets.is_empty() && !spec.group_keys.is_empty()
                    && spec.can_hash_group_inputs())
                || spec.groups_expanded_rows()
                || (!spec.group_keys.is_empty() && spec.group_sets.is_empty() && spec.order.is_empty()
                    && spec.can_hash_group_inputs()
                    && spec.projection.iter().any(|t| t.expression.contains_set_returning_call()))
                || (matches!(node, LogicalPlan::FunctionScan { .. })
                    && !spec.group_keys.is_empty() && spec.can_hash_group_inputs()
                    && spec.order.first().is_none_or(|key| !spec.group_keys.iter().any(|group| group.expression == key.expression)))
                || (group_width.is_some() && spec.order.is_empty() && spec.can_hash_group_inputs())
                // A whole-input window cannot exploit an ordering of the
                // grouping keys. Avoid sorting just to produce the groups.
                || (!spec.group_keys.is_empty() && spec.order.is_empty()
                    && spec.projection.iter().any(|t| matches!(&t.expression, query::Expr::Window(w)
                        if w.specification.partition.is_empty() && w.specification.order.is_empty()))));
        if catalog.hash_aggregation_enabled() && spec.group_keys.len() > 1
            && spec.group_sets.is_empty() && spec.order.is_empty() && spec.can_hash_group_inputs()
            && spec.group_parameters.is_empty() && spec.projection.iter().all(|t| matches!(
                t.expression, query::Expr::Column(_) | query::Expr::Aggregate(_)))
        {
            grouping::reduce(&node, catalog, &mut spec)?;
        }
        if spec.distinct && spec.distinct_on == 0 && spec.order.is_empty() && catalog.hash_aggregation_enabled() {
            spec.hash_distinct |= !catalog.sort_enabled();
            if spec.hash_distinct {
                spec.hash_record = hashable_records(catalog, spec.projection.iter()
                    .filter_map(|t| t.expression.sql_type()).filter(|ty| ty.is_composite()).map(|ty| ty.oid()))?;
            }
        }
        if let LogicalPlan::Filter { input, predicates } = node {
            spec.filter = predicates;
            node = *input;
        }
        if spec.distinct && spec.distinct_on == 0 && spec.order.is_empty() && catalog.hash_aggregation_enabled() {
            spec.fixed_distinct = point_join::fixed_output(&spec, &node);
            spec.hash_distinct |= spec.fixed_distinct.is_some();
        }
        if !catalog.hash_aggregation_enabled() && matches!(node, LogicalPlan::Scan { .. })
            && spec.group_keys.len() > 1 && spec.group_sets.is_empty() && !spec.order.is_empty()
            && spec.group_parameters.is_empty() && spec.projection.iter().all(|t| matches!(
                t.expression, query::Expr::Column(_) | query::Expr::Aggregate(_)))
        {
            grouping::reduce(&node, catalog, &mut spec)?;
        }
        if matches!(node, LogicalPlan::Scan { .. }) && !spec.having.is_empty() {
            grouping::restrict(catalog, &mut spec)?;
            // The scan restriction is visible only after peeling Filter.
            // Without a required order, group filtered input without sorting.
            spec.hash_group |= catalog.hash_aggregation_enabled() && spec.order.is_empty()
                && !spec.group_keys.is_empty() && spec.group_sets.is_empty()
                && !spec.filter.is_empty() && spec.can_hash_group_inputs();
        }
        // A literal VALUES relation can sit inside a correlated probe.
        // Only its enclosing predicate consumes the parent row.
        let local_values = matches!(&node, LogicalPlan::Values { cells } if !cells.iter().any(query::Expr::references_outer));
        if !parents.is_empty() && !local_values && !matches!(node, LogicalPlan::ScalarApply { .. } | LogicalPlan::Set { .. }) {
            // The child receives the completed FROM prefix, just like a scalar
            // subquery. Bind it before evaluating local filters and aggregates.
            let mut parameters = Default::default();
            let count_only = shape::logical_scan(&node).is_some()
                && catalog.index_scans_enabled() && spec.order.is_empty() && spec.filter.is_empty()
                && spec.group_keys.is_empty() && spec.group_sets.is_empty() && spec.having.is_empty()
                && spec.projection.iter().all(|t| matches!(t.expression, query::Expr::OuterColumn { .. }));
            let key = parameterized::lateral_key(catalog, &node, &spec.filter)?;
            let (mut source, slots, origins) = if let Some(keys) = lateral_membership::right_keys(&node, &spec, catalog) {
                lateral_membership::build_right(node,keys,parents,&mut spec.filter,catalog,&mut parameters)?
            } else {
                join_inputs(node, parents, &mut Vec::new(), catalog, &mut parameters)?
            };
            if let Some(id) = key {
                parameterized::bind_lateral(catalog, id, &mut source, parents, &slots, &spec.filter)?;
            }
            // A lateral projection of only outer values needs the multiplicity
            // of the inner relation, including NULLs and duplicate keys.
            if count_only {
                if let Operator { kind: OperatorKind::Scan { table, access }, .. } = &mut source {
                    if let Some(index) = catalog.covering_index(table, &[], &[])? {
                        *access = ScanAccess::Secondary {
                            index: index.storage,
                            key: physical_plan::IndexSearch::Tuple(physical_plan::TupleSearch {
                                heap: None, comparison: query::Comparison::Eq, bound: Vec::new(), bitmap: false,
                            }),
                        };
                        source = Operator::draft(OperatorKind::Projection {
                            input: Box::new(source), expressions: physical_plan::Projection::Prefix(0),
                        });
                    }
                }
            }
            let bindings = PhysicalExprBuilder::correlated(parents, &slots);
            let root = Operator::draft(OperatorKind::BindOuter { input: Box::new(source) });
            let mut plan = builder::project_query(spec, bindings, root, limit)?;
            plan.parameter_types.extend(parameters);
            return Ok((plan, ColumnOrigins::Relations(origins)));
        }
        if parallel && !matches!(node, LogicalPlan::Scan { .. }) {
            return Err(Unsupported.into());
        }
        let mut result = build_source(self, node, parents, first_row, spec, limit, group_width)?;
        empty_project_set::apply(self.catalog, &mut result.0.plan.root)?;
        Ok(result)
    }
}

// The block has supplied the target layout and expression requirements. Choose
// its physical source and attach the projections to the selected access path.
fn build_source<'sql, C: PlanCatalog>(
    builder: &mut PhysicalPlanBuilder<'_, C>,
    mut node: LogicalPlan<'sql>,
    parents: &[&[Vec<u64>]],
    first_row: bool,
    mut spec: ProjectionSpec<'sql>,
    limit: crate::RowLimit,
    group_width: Option<usize>,
) -> Result<PlannedQuery<'sql, C::Table, C::Index>, C::Error> {
    let catalog = &mut *builder.catalog;
    let parallel = builder.parallel;
    match node {
        LogicalPlan::Scan { relation, table, lock } => {
            let mut input = catalog.take_table(&table, &spec.filter)?;
            if let Some(policy) = lock {
                if parallel || !input.ordinary { return Err(Unsupported.into()); }
                spec.lock = Some(scan_lock(policy, &input.origin, &input.slots, 0)?);
            }
            if !parallel && table.index_hints.is_none() && table.sampling.is_none()
                && table.snapshot.is_none() && limit.count.is_none() && limit.offset == 0 {
                if input.ordinary {
                    if let Some(value) = extrema::constant(&spec) {
                        let plan = extrema::first_row(spec, input.handle, value)?;
                        return Ok((plan, ColumnOrigins::SingleTable(input.origin)));
                    }
                }
                if let Some(plan) = extrema::inherited(&mut spec, &input, catalog)? {
                    return Ok((plan, ColumnOrigins::SingleTable(input.origin)));
                }
                if let Some(access) = extrema::choose(&spec, &input, catalog)? {
                    let plan = extrema::project(spec, Operator::draft(OperatorKind::Scan { table: input.handle, access }), catalog.hash_aggregation_enabled())?;
                    return Ok((plan, ColumnOrigins::SingleTable(input.origin)));
                }
            }
            let mut access = scan(
                &mut spec, relation, &table, &mut input, catalog, parallel, limit,
            )?;
            if spec.lock.is_some() && matches!(access, AccessStrategy::Fulltext { .. }) {
                return Err(Unsupported.into());
            }
            let gather = if !parallel && table.index_hints.is_none() && input.ordinary {
                parallel::choose(catalog, &input.handle, &spec, &mut access, limit.count == Some(1))?
            } else { None };
            // Bitmap and index scans own recheck conditions. Only prune
            // residual ranges once a base access path has been selected.
            if matches!(access, AccessStrategy::Base(_) | AccessStrategy::ParallelScan) {
                crate::logical_optimizer::PruneRanges::apply(&mut spec.filter)?;
            }
            let lookup_column;
            let ids = match &access {
                AccessStrategy::Fulltext { output, .. } => {
                    lookup_column = [*output];
                    &lookup_column[..]
                }
                _ => &input.slots[..],
            };
            let bindings = PhysicalExprBuilder::new(ids);
            let root = Operator::draft(OperatorKind::Scan {
                table: input.handle,
                access: builder::scan_access(access),
            });
            let mut result = builder::project_query(spec, bindings, root, limit)?;
            if let Some(gather) = gather {
                gather.apply(&mut result.plan.root);
            } else if !parallel && table.index_hints.is_none() && table.sampling.is_none()
                && table.snapshot.is_none() && !catalog.seqscan_enabled() && catalog.index_scans_enabled() {
                ordered_union::partitions(&mut result.plan.root, catalog)?;
            }
            Ok((result, ColumnOrigins::SingleTable(input.origin)))
        }
        LogicalPlan::OneRow => Ok((
            builder::project_query(spec, PhysicalExprBuilder::new(&[]), Operator::draft(OperatorKind::OneRow), limit)?,
            ColumnOrigins::Relations(vec![]),
        )),
        LogicalPlan::Values { cells } => Ok((
            builder::build_set_values(spec, cells, limit)?,
            ColumnOrigins::Relations(vec![]),
        )),
        LogicalPlan::Inline { .. } => {
            ordered_subquery(&mut node, &mut spec, limit, catalog)?;
            let monotone = window::monotonicity(&node, catalog)?;
            let order = ordered_union::request(&spec, &node);
            let mut parameters = Default::default();
            let mut child = input(node, &[], &[], &[], catalog, &mut parameters)?;
            if let Some(order) = order {
                ordered_union::apply(&mut spec, &mut child, order, catalog)?;
            }
            window::push_conditions(&mut spec, &mut child, &monotone);
            set_cost::merge_ordered_prefix(&mut spec, &mut child);
            catalog.observe_inline(&child.origin, &child.source, &[], &[]);
            let mut plan = builder::project_query(spec, PhysicalExprBuilder::new(&child.slots), outer_node(child.source), limit)?;
            plan.parameter_types.extend(parameters);
            Ok((plan, ColumnOrigins::Relations(vec![child.origin])))
        }
        LogicalPlan::ScalarSubquery { input } => {
            let (child, _) = PhysicalPlanBuilder::new(catalog, false).build_tree(*input)?;
            Ok((
                builder::build_scalar_subquery(spec, limit, child)?,
                ColumnOrigins::Relations(vec![]),
            ))
        }
        _ => build_join_or_set(node, builder, parents, spec, limit, group_width, first_row),
    }
}

// Keep join and set planning temporaries off the stack while descending
// through nested inline queries, especially in unoptimized builds.
fn build_join_or_set<'sql, C: PlanCatalog>(
    mut node: LogicalPlan<'sql>,
    builder: &mut PhysicalPlanBuilder<'_, C>,
    parents: &[&[Vec<u64>]],
    mut spec: ProjectionSpec<'sql>,
    limit: crate::RowLimit,
    group_width: Option<usize>,
    first_row: bool,
) -> Result<PlannedQuery<'sql, C::Table, C::Index>, C::Error> {
    let catalog = &mut *builder.catalog;
    // A streaming parent can stop after the first match, including when
    // a parameterized LIMIT lives in another block. Only prebuild for
    // counts that consume the whole input. Keep short probes for a tiny
    // driver, where even every row can find its match in the first page.
    let full_count = !first_row && limit.count.is_none() && parents.is_empty()
        && multiplicity::cardinality_only(&spec);
    let repeats = |catalog: &C, outer: &LogicalPlan<'_>| -> Result<bool, C::Error> {
        let LogicalPlan::Scan { table, lock: None, .. } = outer else { return Ok(false) };
        Ok(full_count && catalog.analyzed_rows(table)?
            .is_some_and(|rows| !scan_cost::cheap_rescan(rows)))
    };
    match node {
        LogicalPlan::ScalarApply { outer, probes } => {
            let (mut outer, mut filters) = match *outer {
                LogicalPlan::Filter { input, predicates } => (*input, predicates),
                node => (node, Vec::new()),
            };
            if parents.is_empty() && !first_row && limit.count.is_none() && catalog.join_methods().hash {
                if let Some(path) = scalar_join::Path::choose(catalog, &outer, &filters, &probes) {
                    return path.build(outer, probes, spec, limit, catalog);
                }
            }
            let mut parameters = Default::default();
            let mut series = if parents.is_empty() && filters.is_empty() && !first_row
                && limit.count.is_none() && limit.offset == 0
                && parameterized::repeat_after_lookup(catalog, &outer, &probes, &spec)
            {
                let LogicalPlan::Join { left, right, .. } = outer else { unreachable!() };
                outer = *left;
                let Inner::Query(series) = input(*right, &[], &[], &[], catalog, &mut parameters)?.source
                    else { return Err(Unsupported.into()) };
                Some(series)
            } else { None };
            let semi_build = if parents.is_empty() && !first_row && catalog.join_methods().hash
                && probes.len() == 1 {
                lateral_join::semi_filter::estimate(catalog, &outer)?
            } else { None };
            let pair_probe = if parents.is_empty() {
                unique_pairs::existence::choose(catalog, &outer, &filters, &probes, &spec)?
            } else { None };
            let estimate = if parents.is_empty() && probes.len() > 1
                && matches!(filters.as_slice(), [query::Predicate::Truth(query::Expr::Call {
                    function: query::Function::ArrayMember, ..
                })])
                && spec.projection.iter().all(|e| matches!(e.expression, query::Expr::Column(_)))
            {
                computed_semi::estimate(&outer, &probes, catalog)?
            } else { None };
            let existence = if parents.is_empty() {
                exists::estimate(&outer, &filters, &probes, catalog)?
            } else { None };
            let key = if parents.is_empty() { None } else {
                parameterized::lateral_key(catalog, &outer, &filters)?
            };
            let array_candidate = parents.is_empty() && !catalog.seqscan_enabled()
                && catalog.index_scans_enabled() && catalog.join_methods().nested_loop
                && matches!(&outer, LogicalPlan::Scan { lock: None, table, .. } if table.index_hints.is_none());
            let target = take_lock(&mut outer);
            if !parents.is_empty() && target.is_some() { return Err(Unsupported.into()); }
            let mut scopes = parents.to_vec();
            let (mut root, slots, origins) = join_inputs(outer, &scopes, &mut filters, catalog, &mut parameters)?;
            let unlocked = target.is_none();
            if let Some(id) = key {
                parameterized::bind_lateral(catalog, id, &mut root, parents, &slots, &filters)?;
            }
            bind_lock(&mut spec, target, &origins, &slots)?;
            if !parents.is_empty() {
                root = Operator::draft(OperatorKind::BindOuter { input: Box::new(root) });
            }
            let after = spec.group_probe_ids()?;
            let (post, pre): (Vec<_>, Vec<_>) = probes.into_iter()
                .partition(|(id, _)| after.contains(id));
            let (post_ids, post): (Vec<_>, Vec<_>) = post.into_iter().unzip();
            if post.iter().any(|probe| match probe {
                crate::ScalarProbe::Rows(row) => !row.independent && group_width.is_none(),
                crate::ScalarProbe::RowTest{..} => true,
                crate::ScalarProbe::Query { independent, .. } => !independent,
            }) {
                return Err(Unsupported.into());
            }
            let mut group_layout = Vec::new();
            if let Some(width) = group_width {
                group_layout.push(vec![0; width]);
            }
            let mut post_plans = Vec::with_capacity(post.len());
            for probe in post {
                let correlated = matches!(&probe, crate::ScalarProbe::Rows(row) if !row.independent);
                let parent = [group_layout.as_slice()];
                let scopes = if correlated { &parent[..] } else { &[] };
                post_plans.extend(build_probes(vec![probe], scopes, false, catalog, &mut parameters)?);
            }
            let post = post_plans;
            let array = if array_candidate && slots.len() == 1 {
                values_join::array(catalog, &root, &slots[0], &filters, &pre)?
            } else { None };
            if let Some((path, target, key)) = array {
                let probes = build_probes(pre.into_iter().map(|(_, p)| p).collect(), &[], false, catalog, &mut parameters)?;
                root = path.apply_array(root, probes, target, &mut spec, key)?;
                let bindings = PhysicalExprBuilder::new(&slots[0]);
                let mut plan = builder::project_with_probes(spec, bindings, root, limit, post_ids.into_iter().zip(post).collect())?;
                plan.parameter_types.extend(parameters);
                return Ok((plan, ColumnOrigins::Relations(origins)));
            }
            let (ids, probes): (Vec<_>, Vec<_>) = pre.into_iter().unzip();
            let semi = filters.iter().find_map(|p| {
                let query::Predicate::Exists { query: query::Expr::Subquery { index, .. }, negated: false } = p else { return None };
                ids.iter().position(|id| id == index)
            });
            let mut bindings = PhysicalExprBuilder::correlated(&scopes, &slots).with_scalar_ids(ids);
            scopes.push(&slots);
            if !probes.is_empty() {
                let mut plans = build_probes(probes, &scopes, true, catalog, &mut parameters)?;
                // Without a covering probe, reading the inner table may run
                // row policies. Retain the original number of evaluations.
                if series.is_some() && !plans.iter().all(parameterized::covered_lookup) {
                    if let Some(series) = series.take() {
                        root = product::expand_sorted(root, slots[0].len(), series);
                    }
                }
                if let Some(path) = pair_probe {
                    if let Some(keys) = path.apply(catalog, &mut root, &slots, &mut plans)? {
                        let bindings = PhysicalExprBuilder::join(keys.iter().map(std::slice::from_ref).collect());
                        let mut plan = builder::project_query(spec, bindings, root, limit)?;
                        plan.parameter_types.extend(parameters);
                        return Ok((plan, ColumnOrigins::Relations(origins)));
                    }
                }
                if !parents.is_empty() {
                    lateral_membership::constrain_equal_keys(&mut filters, &plans);
                }
                if let Some(choice) = existence {
                    choice.apply(catalog, &mut root, &mut plans, &spec, &filters, &slots)?;
                }
                // A restriction on the correlation key bounds both inputs.
                // A selective equality on another attribute bounds only the
                // outer side, so try building a small hash table there.
                if let Some(physical_plan::ProbeKind::IntegerExists { outer, strategy, .. }) =
                    semi.and_then(|i| plans.get_mut(i)).map(|p| &mut p.kind)
                {
                    if parents.is_empty() && unlocked && matches!(root, Operator { kind: OperatorKind::Scan { .. }, .. })
                        && access::selective_outer(&filters, &slots[0], outer.0)
                    {
                        let local = filters.extract_if(.., |p| matches!(p, query::Predicate::Compare { .. }));
                        let predicates = local.map(|p| bindings.predicate(&p)).collect::<Result<_, _>>()?;
                        root = Operator::draft(OperatorKind::Filter { input: Box::new(root), predicates: physical_expr::ExpressionGroup::predicates(predicates)});
                        *strategy = physical_plan::ExistsStrategy::HashOuter;
                    }
                }
                // A rejected driver key must not invoke a scalar sublink.
                if parents.is_empty() && unlocked && slots.len() == 1
                    && matches!(root, Operator { kind: OperatorKind::Scan { .. }, .. })
                    && matches!(plans.as_slice(), [p] if matches!(p.kind,physical_plan::ProbeKind::Scalar(_)) && !p.fixed_for_scan())
                    && !filters.is_empty() && filters.iter().all(|p| matches!(p,query::Predicate::NullTest { row_width: None,
                        operand: query::Expr::Column(query::ColumnRef::Column(v)), negated: true
                    } if v.relation.0 == 0))
                {
                    let predicates = filters.drain(..).map(|p| bindings.predicate(&p)).collect::<Result<_, _>>()?;
                    root = Operator::draft(OperatorKind::Filter { input: Box::new(root), predicates: physical_expr::ExpressionGroup::predicates(predicates)});
                }
                let apply = |input, probes| Operator::draft(OperatorKind::ScalarApply { outer: Box::new(input), probes });
                let nested = if parents.is_empty() && semi == Some(0) && filters.len() == 1 && unlocked
                    && matches!(root, Operator { kind: OperatorKind::Scan { .. }, .. }) && catalog.join_methods().nested_loop
                {
                    computed_semi::nested(&mut plans)
                } else { None };
                let membership = if !parents.is_empty() && unlocked && slots.len() == 1
                    && matches!(root, Operator { kind: OperatorKind::BindOuter { .. }, .. })
                    && spec.projection.iter().all(|t| matches!(t.expression, query::Expr::Column(_)))
                {
                    let prefix = parents.iter().flat_map(|scope| scope.iter()).map(Vec::len).sum();
                    lateral_membership::take(&filters, &mut plans, prefix, slots[0].len(), catalog.join_methods())
                } else { None };
                root = if let Some(path) = membership {
                    filters.clear();
                    path.apply(root)
                } else if let Some((inner, condition)) = nested {
                    filters.clear();
                    Operator::draft(OperatorKind::Join {
                        outer: Box::new(root), inner: Inner::Table(inner), condition,
                        method: physical_plan::JoinMethod::NestedLoop { probe: None },
                    })
                } else if let (Some(cost), [filter], [columns]) = (estimate, filters.as_slice(), slots.as_slice()) {
                    let predicate = bindings.predicate(filter)?;
                    filters.clear();
                    match computed_semi::prepare(catalog, cost, columns.len(), &mut plans, &predicate)? {
                        Some(join) => join.apply(root, plans),
                        None => Operator::draft(OperatorKind::Filter {
                            input: Box::new(apply(root, plans)), predicates: physical_expr::ExpressionGroup::predicates(vec![predicate]),
                        }),
                    }
                } else {
                    apply(root, plans)
                };
            }
            if !filters.is_empty() {
                let mut predicates = filters.iter().map(|p| bindings.predicate(p)).collect::<Result<Vec<_>, _>>()?;
                if !parents.is_empty() && unlocked {
                    let prefix = parents.iter().flat_map(|p|p.iter()).map(Vec::len).sum();
                    lateral_join::gates::startup(&mut root, prefix, &slots, &mut predicates);
                }
                if !predicates.is_empty() {
                    root = Operator::draft(OperatorKind::Filter { input: Box::new(root), predicates: physical_expr::ExpressionGroup::predicates(predicates)});
                }
            }
            if existence.is_some() {
                exists::partition(catalog, &mut root)?;
            }
            let mut plan = builder::project_with_probes(
                spec, bindings, root, limit, post_ids.into_iter().zip(post).collect(),
            )?;
            if let Some(series) = series {
                plan.plan.root = product::expand_sorted(plan.plan.root, plan.plan.output.len(), series);
            }
            if let Some(build_left) = semi_build.filter(|_| unlocked) {
                lateral_join::semi_filter::apply(&mut plan.plan.root, &slots, build_left);
            }
            plan.parameter_types.extend(parameters);
            Ok((plan, ColumnOrigins::Relations(origins)))
        }
        LogicalPlan::SubqueryFilter { outer, inner, predicates, test, negated, stream_keys } => {
            let methods = catalog.join_methods();
            let filtered_pair = !negated && !predicates.is_empty()
                && matches!(test.as_ref(), crate::SubqueryTest::Quantified { left: query::Expr::Row(_), .. })
                && predicates.iter().all(|p| access::can_prefilter(p, RelationIndex(0)))
                && repeats(catalog, &outer)?;
            if !negated && !first_row && parents.is_empty() && methods.hash {
                if let Some(required)=nullable_any::request(&outer,&inner,&predicates,&test,&spec) {
                    return required.build(*outer,*inner,&predicates,&test,spec,limit,catalog);
                }
            }
            if !negated && parents.is_empty() && spec.filter.is_empty()
                && matches!(&*test, crate::SubqueryTest::Exists { negated: false })
            {
                if let Some(keys) = fixed_exists::choose(&outer, &inner, &predicates) {
                    return fixed_exists::build(*outer, *inner, keys, spec, limit, catalog);
                }
            }
            let parallel_semi_rows = match outer.as_ref() {
                LogicalPlan::Scan{table,lock:None,..} if !negated && methods.hash && methods.parallel_hash
                    && matches!(test.as_ref(),crate::SubqueryTest::Exists{negated:false})
                    && !spec.filter.is_empty() && !first_row =>
                    catalog.estimated_rows(table)?,
                _=>None,
            };
            let values = if !negated && predicates.is_empty() {
                values_join::estimate(catalog, &outer, &inner, &test)?
            } else { None };
            let pairs = !negated && predicates.is_empty()
                && unique_pairs::candidate(catalog, &outer, &inner, &test, &spec)?;
            let mut pair_columns = Vec::new();
            let mut partition_member = if !pairs && !negated && !first_row && methods.partitionwise
                && methods.hash && parents.is_empty() && predicates.is_empty() && spec.filter.is_empty()
                && matches!(test.as_ref(), crate::SubqueryTest::Quantified { any: true, .. }) {
                partition_pairs::membership::joined(&outer, &inner, &spec)
            } else { None };
            let hash_expansion = !negated && predicates.is_empty()
                && joined_membership::hash_expansion(catalog, &outer, &inner)?;
            let merge = joined_membership::prefer_merge(catalog, &inner)?;
            let point_anti = !negated && parents.is_empty() && spec.filter.is_empty()
                && anti::prefer_points(catalog, &outer, &inner, &test)?;
            let merge_outer = !negated && predicates.is_empty()
                && matches!(&*test, crate::SubqueryTest::Quantified { any: false, .. })
                && joined_membership::prefer_merge(catalog, &outer)?;
            let mut parameters = Default::default();
            let mut outer = *outer;
            let target = take_lock(&mut outer);
            let mut columns = Vec::new();
            let (outer, slots, origins) = if matches!(outer, LogicalPlan::Scan { .. }) {
                let scan = input(outer, &[], &[], &[], catalog, &mut parameters)?;
                columns = scan.columns;
                (outer_node(scan.source),vec![scan.slots],vec![scan.origin])
            } else if let Some(path) = partition_member.as_mut() {
                join_tree(outer, &[], &mut spec.filter, catalog, &mut parameters,
                    JoinRequest { output_columns: Some(&mut path.columns), ..Default::default() })?
            } else if pairs {
                join_tree(outer, &[], &mut spec.filter, catalog, &mut parameters,
                    JoinRequest { output_columns: Some(&mut pair_columns), ..Default::default() })?
            } else if target.is_none() && spec.filter.is_empty()
                && product::prefer_left_buffer(&outer, &spec.filter, catalog)? {
                product::build_reversed(outer, &mut spec, catalog, &mut parameters, None)?
            } else {
                join_inputs(outer, &[], &mut spec.filter, catalog, &mut parameters)?
            };
            let unlocked = target.is_none();
            let allow_semi = !stream_keys && !negated && target.is_none() && slots.len() == 1 && methods.hash;
            bind_lock(&mut spec, target, &origins, &slots)?;
            let mut outer = outer;
            let branch=if allow_semi && predicates.is_empty() && spec.filter.is_empty() && !first_row
                && catalog.index_scans_enabled() && matches!(outer,Operator { kind: OperatorKind::Scan{..}, .. }) {
                branch_membership::choose(&inner,&test)
            } else {None};
            let unique_member = if allow_semi && predicates.is_empty() && !first_row && spec.filter.is_empty() {
                joined_membership::unique_member(catalog, &inner, &test)?
            } else { false };
            let unique_probe = if unlocked && !negated && !first_row && parents.is_empty()
                && spec.filter.is_empty() && slots.len() == 1 && matches!(outer, Operator { kind: OperatorKind::Scan { .. }, .. })
                && matches!(test.as_ref(), crate::SubqueryTest::Exists { negated: false })
            {
                exists::unique_probe(catalog, &inner, &slots[0], &predicates)?
            } else { None };
            let filter_inner = unlocked && !negated && !first_row && parents.is_empty()
                && slots.len() == 1 && spec.filter.is_empty() && methods.nested_loop
                && !methods.hash && !methods.merge && !predicates.is_empty();
            let group_inner = filter_inner && correlated_semi::FilteredKey::prefer_groups(catalog, &inner, &test)?;
            let streaming=branch.is_some();
            let mut inner = if let Some(path)=branch {
                branch_membership::build(path,*inner,catalog,&mut parameters)?
            } else {input(*inner, &[], &[], &[], catalog, &mut parameters)?};
            let mut bindings = PhysicalExprBuilder::join(slots.iter().map(Vec::as_slice).collect());
            let mut test = *test;
            let mut predicates = predicates;
            if matches!(&test, crate::SubqueryTest::Quantified { right: query::Expr::OuterColumn { .. }, .. })
                && matches!(inner.source, Inner::Table(_)) {
                // A proven local NOT NULL restriction is redundant, but says
                // nothing about a projected column of the parent query.
                predicates.retain(|p| {
                    let query::Predicate::NullTest { row_width: None, operand: query::Expr::Column(query::ColumnRef::Column(v)), negated: true } = p else { return true };
                    v.relation.0 != 0 || !inner.columns.iter().any(|c| {
                        c.not_null_for_read && v.catalog_id().is_some_and(|id| id.0 == c.id)
                    })
                });
            }
            if let Some(path) = partition_member {
                path.apply(catalog, &mut outer, &slots, &mut spec)?;
                if partition_pairs::membership::extend(catalog, &mut outer, &slots, &inner, &test)? {
                    let mut plan = builder::project_query(spec, bindings, outer, limit)?;
                    plan.parameter_types.extend(parameters);
                    return Ok((plan, ColumnOrigins::Relations(origins)));
                }
            }
            let merge_semi = !negated && unlocked && slots.len()==1 && !methods.hash
                && !methods.nested_loop && methods.merge && catalog.sort_enabled();
            if (allow_semi || merge_semi) && methods.partitionwise && parents.is_empty() && !first_row {
                if (merge_semi || methods.nested_loop && methods.merge && catalog.index_scans_enabled())
                    && catalog.sort_enabled() && predicates.is_empty() {
                    if let Some(root) = partition_pairs::membership::driver::build(
                        catalog, &outer, &slots[0], &columns, &mut inner, &test, &spec,
                    )? {
                        spec.filter.clear();
                        spec.order.clear();
                        let mut plan = builder::project_query(spec, bindings, root, limit)?;
                        plan.parameter_types.extend(parameters);
                        return Ok((plan, ColumnOrigins::Relations(origins)));
                    }
                }
                if let Some(root) = partition_pairs::membership::build(catalog, &outer, &slots[0],
                    &columns, &inner, &predicates, &test, &spec.filter)? {
                    spec.filter.clear();
                    let mut plan = builder::project_query(spec, bindings, root, limit)?;
                    plan.parameter_types.extend(parameters);
                    return Ok((plan, ColumnOrigins::Relations(origins)));
                }
            }
            if let Some(rows) = parallel_semi_rows.filter(|_| allow_semi) {
                if let Some((scan,probe,key))=exists::parallel_semi(catalog,&outer,&slots[0],&inner,&spec.filter,&predicates,rows)? {
                    use physical_plan::{Projection,JoinMethod,JoinOutput,InnerReuse,JoinCondition};
                    let predicates=spec.filter.drain(..).map(|p|bindings.predicate(&p)).collect::<Result<_,_>>()?;
                    let filtered=Operator::draft(OperatorKind::Filter{input:Box::new(outer),predicates: physical_expr::ExpressionGroup::predicates(predicates)});
                    let probe_input=Operator::draft(OperatorKind::Projection{input:Box::new(filtered),expressions:Projection::Prefix(slots[0].len())});
                    let join=Operator::draft(OperatorKind::Join{
                        outer:Box::new(probe_input),inner:inner.source,
                        method:JoinMethod::Hash{outer:vec![probe],inner:key},
                        condition:JoinCondition{reuse:InnerReuse::Scan,on_probes:Vec::new(),lateral:false,parent_width:0,
                            predicates: Default::default(),output:JoinOutput::Semi,left_nulls:None},
                    });
                    let root=Operator::draft(OperatorKind::Gather{mode: physical_plan::GatherMode::Ranges,input:Box::new(join),splits:scan.splits,leader_end:scan.leader_end,keys:Vec::new()});
                    let mut plan=builder::project_query(spec,bindings,root,limit)?;
                    plan.parameter_types.extend(parameters);
                    return Ok((plan,ColumnOrigins::Relations(origins)));
                }
            }
            if allow_semi && matches!(inner.source, Inner::Table(_)) && matches!(outer, Operator { kind: OperatorKind::Scan { .. }, .. }) {
                if predicates.is_empty() && catalog.hash_aggregation_enabled() && !first_row {
                    if let Some((keys, predicate)) = correlated_semi::Keys::repeated(&test, &slots[0]) {
                        let filtered = Operator::draft(OperatorKind::Filter { input: Box::new(outer), predicates: physical_expr::ExpressionGroup::predicates(vec![predicate])});
                        let root = keys.join(filtered, &slots[0], inner)?;
                        let mut plan = builder::project_query(spec, bindings, root, limit)?;
                        plan.parameter_types.extend(parameters);
                        return Ok((plan, ColumnOrigins::Relations(origins)));
                    }
                }
                if let Some(keys) = correlated_semi::Keys::filter(&test, &predicates) {
                    let root = keys.join(outer, &slots[0], inner)?;
                    let mut plan = builder::project_query(spec, bindings, root, limit)?;
                    plan.parameter_types.extend(parameters);
                    return Ok((plan, ColumnOrigins::Relations(origins)));
                }
            }
            if unlocked && !negated && slots.len()==1 && matches!(test, crate::SubqueryTest::Exists { negated:true }) {
                if let Some(path) = right_anti::choose(catalog,&outer,&inner,&slots[0],&predicates,&spec.filter)? {
                    let root=path.build(outer,inner.source,&columns,&slots[0],&mut bindings,&mut spec.filter)?;
                    let mut plan=builder::project_query(spec,bindings,root,limit)?;
                    plan.parameter_types.extend(parameters);
                    return Ok((plan,ColumnOrigins::Relations(origins)));
                }
            }
            let mut anti = anti::method(catalog.join_methods(), &columns, &slots, &inner, &predicates, &mut test, negated);
            let computed = if anti.is_none() && !negated && predicates.is_empty() {
                anti::projected(catalog, &columns, &slots, &mut outer, &mut inner, &test, &mut bindings, merge)?
            } else { None };
            let restrict_driver = unlocked && !negated && !merge_outer && parents.is_empty()
                && slots.len() == 1 && matches!(outer, Operator { kind: OperatorKind::Scan { .. }, .. })
                && matches!(inner.source, Inner::Table(_))
                && quantified_driver_filter(&test, &predicates, &spec.filter);
            let filtered_pair = filtered_pair
                && matches!(&inner.source, Inner::Table(table) if catalog.can_prefilter_scan(table)?);
            let (mut predicates, mut physical) =
                bindings.subquery_with_pair_filter(&inner.slots, &predicates, &test, filtered_pair)?;
            if let (Some((outer_slot, key)), Inner::Table(table)) = (unique_probe, &inner.source) {
                use physical_plan::{InnerReuse, JoinCondition, JoinOutput, Projection};
                if let Some(path) = catalog.strict_point_index(table, key)?
                    .filter(|p| !p.fetch_heap && p.positions == [0])
                {
                    let Inner::Table(table) = inner.source else { unreachable!() };
                    let probe = Operator::draft(OperatorKind::IndexNestedLoopJoin(physical_plan::IndexNestedLoopJoin {
                        outer: Box::new(outer), inner: IndexProbe { table, index: path.storage },
                        outer_slot, suffix: None,
                        condition: JoinCondition {
                            reuse: InnerReuse::Scan, on_probes: Vec::new(), lateral: false,
                            parent_width: 0, predicates: physical_expr::ExpressionGroup::predicates(predicates), output: JoinOutput::Matches, left_nulls: None,
                        },
                    }));
                    let root = Operator::draft(OperatorKind::Projection {
                        input: Box::new(probe), expressions: Projection::Prefix(slots[0].len()),
                    });
                    let mut plan = builder::project_query(spec, bindings, root, limit)?;
                    plan.parameter_types.extend(parameters);
                    return Ok((plan, ColumnOrigins::Relations(origins)));
                }
            }
            if point_anti && anti::point(catalog, &mut inner.source, &inner.slots, &inner.columns,
                &physical, anti.as_ref(), &test)? {
                use physical_plan::{InnerReuse, JoinCondition, JoinMethod, JoinOutput};
                let root = Operator::draft(OperatorKind::Join {
                    outer: Box::new(outer), inner: inner.source,
                    method: JoinMethod::NestedLoop { probe: None },
                    condition: JoinCondition {
                        reuse: InnerReuse::Scan, on_probes: Vec::new(), lateral: true,
                        parent_width: 0, predicates: physical_expr::ExpressionGroup::predicates(predicates), output: JoinOutput::Anti, left_nulls: None,
                    },
                });
                let mut plan = builder::project_query(spec, bindings, root, limit)?;
                plan.parameter_types.extend(parameters);
                return Ok((plan, ColumnOrigins::Relations(origins)));
            }
            if unlocked && !negated && slots.len()==1 && !first_row && catalog.join_methods().merge
                && catalog.sort_enabled() && matches!(inner.source,Inner::Query(_)) {
                if let physical_plan::SubqueryTest::Exists { negated:true, membership:Some(keys),.. } = &physical {
                    let root = Operator::draft(OperatorKind::Join {
                        outer:Box::new(outer),inner:inner.source,
                        method:physical_plan::JoinMethod::Merge{keys:vec![*keys]},
                        condition:physical_plan::JoinCondition{
                            predicates: physical_expr::ExpressionGroup::predicates(predicates), output:physical_plan::JoinOutput::Anti, left_nulls:None,
                            on_probes:Vec::new(),lateral:false,parent_width:0,reuse:physical_plan::InnerReuse::Scan,
                        },
                    });
                    let mut plan=builder::project_query(spec,bindings,root,limit)?;
                    plan.parameter_types.extend(parameters);
                    return Ok((plan,ColumnOrigins::Relations(origins)));
                }
            }
            if pairs {
                if let Some(path) = unique_pairs::choose(catalog, &outer, &slots, &inner, &physical, &spec)? {
                    let root = path.apply(outer, inner.source, &slots, pair_columns, &mut spec, &test)?;
                    let mut plan = builder::project_query(spec, bindings, root, limit)?;
                    plan.parameter_types.extend(parameters);
                    return Ok((plan, ColumnOrigins::Relations(origins)));
                }
            }
            if let Some(estimate) = values {
                if let Some(path) = estimate.choose(catalog, &outer, &inner, &physical, slots[0].len())? {
                    let crate::SubqueryTest::Quantified { left, .. } = &test else { return Err(Unsupported.into()) };
                    let key = match left {
                        query::Expr::Row(fields) => fields.first().ok_or(Unsupported)?,
                        e => e,
                    };
                    let root = path.apply(outer, inner.source, &mut spec, key)?;
                    let mut plan = builder::project_query(spec, bindings, root, limit)?;
                    plan.parameter_types.extend(parameters);
                    return Ok((plan, ColumnOrigins::Relations(origins)));
                }
            }
            if catalog.join_methods().hash && !negated && predicates.is_empty() {
                if let (crate::SubqueryTest::Quantified { left, operator, right, any: true },
                    physical_plan::SubqueryTest::Quantified { numeric_probe, .. }, Inner::Query(plan))
                    = (&test, &mut physical, &inner.source)
                {
                    let floating_type = |e: &query::Expr| matches!(e.sql_type().and_then(|t| t.builtin()),
                        Some(sql_types::Oid::FLOAT4 | sql_types::Oid::FLOAT8));
                    if access::key_comparison(*operator) == Some(query::Comparison::Eq)
                        && floating_type(left) && floating_type(right)
                        && !left.is_volatile() && !left.references_outer()
                        && matches!(right, query::Expr::Column(query::ColumnRef::Column(v))
                            if v.identity == query::ColumnIdentity::Output(query::OutputOrdinal(0)))
                        && plan.output.len() == 1
                    {
                        *numeric_probe = Some((bindings.expression(left)?, physical_expr::InputSlot(0)));
                    }
                }
            }
            if let Some((method, equality)) = computed {
                anti = Some(method);
                physical = physical_plan::SubqueryTest::Quantified {
                    comparison: equality, any: true, text: None, numeric_probe: None, pair: None, membership: None,
                };
            }
            if let (crate::SubqueryTest::Quantified {
                left, right, operator: query::ComparisonOperator::UserComparison(procedure), any: true,
            }, physical_plan::SubqueryTest::Quantified { text, .. }) = (&test, &mut physical) {
                if predicates.is_empty() {
                    if let Some(def) = catalog.comparison_function(procedure.oid)? {
                        if let (Some(keys), query::Expr::Column(query::ColumnRef::Column(var))) =
                            (def.text_probe_keys(left, right), right) {
                            if let Some(slot) = inner.slots.iter().position(|&id| Some(query::CatalogColumnId(id)) == var.catalog_id()) {
                                let keys = keys.iter().map(|(e, reversed)| Ok((bindings.expression(e)?, *reversed)))
                                    .collect::<Result<Vec<_>, PlanBuildError>>()?;
                                *text = Some(physical_plan::TextProbe { inner: physical_expr::InputSlot(slot), keys });
                            }
                        }
                    }
                }
            }
            if negated && anti.is_none() {
                // NOT (x op ANY S) is (NOT (x op y)) ALL S. Negate
                // each comparison, preserving UNKNOWN for nullable keys.
                let physical_plan::SubqueryTest::Quantified { comparison, any, .. } = &mut physical
                    else { return Err(Unsupported.into()) };
                *comparison = physical_expr::PhysicalExpr::try_new(
                    physical_expr::PhysicalExprKind::Not(comparison.clone()), sql_types::Oid::BOOL.sql_type(),
                ).map_err(|_| Unsupported)?;
                *any = !*any;
            }
            if !negated && anti.is_none() && predicates.is_empty()
                && (hash_expansion || catalog.join_methods().nested_loop) {
                if let Some(condition) = joined_membership::repeated_key(&mut inner.source, &mut physical, hash_expansion)? {
                    let root = Operator::draft(OperatorKind::Join {
                        outer: Box::new(outer), inner: inner.source, condition,
                        method: physical_plan::JoinMethod::NestedLoop { probe: None },
                    });
                    let mut plan = builder::project_query(spec, bindings, root, limit)?;
                    plan.parameter_types.extend(parameters);
                    return Ok((plan, ColumnOrigins::Relations(origins)));
                }
            }
            if let physical_plan::SubqueryTest::Quantified { pair, .. } = &mut physical {
                if pair.is_some() {
                    product::reuse_cross_input(&mut outer);
                    if let Inner::Query(plan) = &mut inner.source {
                        product::reuse_cross_input(&mut plan.root);
                        if !window_over_scan(&plan.root) { *pair = None; }
                    }
                    if negated { *pair = None; }
                }
            }
            // A covering index changes a table probe into an Inner::Query
            // that the hash join drains in full before testing the first key.
            // Retain the reopenable table probe for the inner membership too.
            if !stream_keys && unlocked && slots.len() == 1 && spec.filter.is_empty() && !first_row
                && catalog.join_methods().hash && matches!(outer, Operator { kind: OperatorKind::Scan { .. }, .. })
            {
                use physical_plan::{SubqueryTest, JoinCondition, JoinOutput, JoinMethod, InnerReuse};
                match &physical {
                    SubqueryTest::Exists { membership: Some((_, key)), .. } => {
                        reduce::cover_key(catalog, &mut inner.source, &inner.slots, &inner.columns, *key)?;
                    }
                    SubqueryTest::Quantified { membership: Some((probe, key)), comparison, any, .. }
                        if anti.is_none() && predicates.is_empty() => {
                        if streaming && *any && !negated && key.0==0 {
                            let layout=slots[0].iter().map(|id|columns.iter().find(|c|c.id==*id)
                                .map(|c|c.column_type.clone()).ok_or(Unsupported)).collect::<Result<Vec<_>,_>>()?;
                            if spec.order.is_empty() && spec.group_keys.is_empty() && spec.having.is_empty()
                                && spec.projection.iter().all(|p|matches!(p.expression,query::Expr::SignedInteger{..})) {
                                let Operator { kind: OperatorKind::Scan{table,..}, .. }=outer else{return Err(Unsupported.into())};
                                let mut source=Inner::Table(table);
                                reduce::cover_key(catalog,&mut source,&slots[0],&columns,*probe)?;
                                outer=outer_node(source);
                            }
                            let root=branch_membership::semi(inner.source,outer,*probe,layout)?;
                            let mut plan=builder::project_query(spec,bindings,root,limit)?;
                            plan.parameter_types.extend(parameters);
                            return Ok((plan,ColumnOrigins::Relations(origins)));
                        }
                        // A negative membership test still consumes only
                        // the key. Keep its three-valued subquery test even
                        // when the scan can be covered.
                        let covered = unique_member || reduce::cover_key(catalog, &mut inner.source,
                            &inner.slots, &inner.columns, *key)?;
                        if *any && !negated && covered {
                            let root = Operator::draft(OperatorKind::Join {
                                outer: Box::new(outer), inner: inner.source,
                                method: JoinMethod::Hash { outer: vec![*probe], inner: *key },
                                condition: JoinCondition {
                                    reuse: InnerReuse::Scan, on_probes: Vec::new(), lateral: false,
                                    parent_width: 0, predicates: physical_expr::ExpressionGroup::predicates(vec![comparison.clone()]),
                                    output: if unique_member {JoinOutput::Matches} else {JoinOutput::Semi}, left_nulls: None,
                                },
                            });
                            let root=if unique_member {
                                Operator::draft(OperatorKind::Projection{input:Box::new(root),expressions:physical_plan::Projection::Prefix(slots[0].len())})
                            }else{root};
                            let mut plan = builder::project_query(spec, bindings, root, limit)?;
                            plan.parameter_types.extend(parameters);
                            return Ok((plan, ColumnOrigins::Relations(origins)));
                        }
                    }
                    _ => {}
                }
            }
            let logical = test;
            let test = physical;
            let filtered_key = if filter_inner && matches!(inner.source, Inner::Table(_))
            {
                correlated_semi::FilteredKey::choose(slots[0].len(), &logical, &test, &predicates)
            } else { None };
            let root = if let Some(key) = filtered_key {
                let mut layout = Vec::new();
                inner.append_columns(&mut layout)?;
                key.join(outer, inner.source, layout, group_inner, slots[0].len())?
            } else if let Some(method) = anti {
                let physical_plan::SubqueryTest::Quantified {comparison,..}=test else {return Err(Unsupported.into())};
                predicates.push(comparison);
                let reuse = if matches!(method, physical_plan::JoinMethod::NestedLoop { .. }) {
                    physical_plan::InnerReuse::Materialize
                } else { physical_plan::InnerReuse::Scan };
                Operator::draft(OperatorKind::Join {
                    outer: Box::new(outer), inner:inner.source, method,
                    condition: physical_plan::JoinCondition {
                        reuse,on_probes:Vec::new(),lateral:false,parent_width:0,
                        predicates: physical_expr::ExpressionGroup::predicates(predicates),output:physical_plan::JoinOutput::Anti,left_nulls:None,
                    },
                })
            } else {
                if restrict_driver {
                    let local = spec.filter.drain(..)
                        .map(|p| bindings.predicate(&p)).collect::<Result<_, _>>()?;
                    outer = Operator::draft(OperatorKind::Filter { input: Box::new(outer), predicates: physical_expr::ExpressionGroup::predicates(local)});
                }
                let filter = if stream_keys && matches!(inner.source, Inner::Query(_)) {
                    // Only the proven independent positive membership can discard a partial
                    // build and reopen its input without repeating observable expressions.
                    if !matches!(&inner.source, Inner::Query(plan) if plan.output.len() == 1)
                        || !predicates.is_empty() || !matches!(&test, physical_plan::SubqueryTest::Quantified {
                            any: true, membership: Some((_, InputSlot(0))), ..
                        })
                    {
                        return Err(Unsupported.into());
                    }
                    Operator::draft(OperatorKind::SubqueryFilter {
                        outer: Box::new(outer), inner: inner.source, predicates: Default::default(),
                        test, materialize: false,
                    })
                } else {
                    Operator::subquery_filter(Box::new(outer), inner.source, predicates, test)
                };
                if merge_outer {
                    joined_membership::restrict_preserved(catalog, filter, &slots, &logical)?
                } else { filter }
            };
            let mut plan = builder::project_query(spec, bindings, root, limit)?;
            plan.parameter_types.extend(parameters);
            Ok((plan, ColumnOrigins::Relations(origins)))
        }
        LogicalPlan::Join { .. } | LogicalPlan::FunctionScan { .. } | LogicalPlan::Sample { .. } => {
            if access::match_predicate(&spec.filter).is_some() {return Err(Unsupported.into());}
            let mut parameters = Default::default();
            let methods = catalog.join_methods();
            // A bounded consumer may stop before the first inner scan
            // finishes. Do not replace its streaming path with an eager build.
            let buffer_range = parents.is_empty() && methods.nested_loop && methods.materialize
                && limit.count.is_none() && !builder.page_limited && !first_row && !catalog.locks_rows()
                && lateral_join::range::fits(&node, &spec.filter, catalog)?;
            let filtered = if parents.is_empty() && methods.nested_loop && !methods.hash && !methods.merge {
                lateral_join::filtered::columns(&node)
            } else { None };
            let direct = values_join::Direct::candidate(catalog, &node, &spec.filter)?;
            let target = take_lock(&mut node);
            let ordered_series = if target.is_none() && parents.is_empty() && methods.nested_loop {
                let budget = if methods.materialize { catalog.work_mem_bytes() } else { None };
                series_order::strategy(&node, &spec, budget)
            } else { None };
            let local_widths = if methods.partitionwise && methods.hash && target.is_none() && parents.is_empty() {
                lateral_join::independent::widths(catalog, &node)
            } else { None };
            let partition_probe = if methods.partitionwise && methods.nested_loop
                && target.is_none() && parents.is_empty() && catalog.index_scans_enabled()
                && spec.filter.iter().all(query::Predicate::is_immutable)
            {
                partition_pairs::probe::candidate(&node, catalog).filter(|input| match input {
                    partition_pairs::probe::Input::Single => !methods.hash && !methods.merge,
                    partition_pairs::probe::Input::Pair(..) => methods.hash || !methods.merge,
                })
            } else { None };
            let external = if methods.partitionwise && methods.hash && methods.nested_loop
                && target.is_none() && parents.is_empty() && catalog.index_scans_enabled()
                && catalog.covering_scans_enabled() {
                partition_pairs::external::request(&node, &spec)
            } else { None };
            let mut probe_columns = Vec::new();
            let mut full_columns = Vec::new();
            let full_chain = methods.partitionwise && methods.hash && target.is_none()
                && parents.is_empty() && spec.filter.iter().all(query::Predicate::is_immutable)
                && partition_pairs::full_chain::candidate(&node);
            let ordered_key = methods.partitionwise && methods.hash && methods.merge && methods.nested_loop
                && target.is_none() && parents.is_empty() && !catalog.seqscan_enabled()
                && catalog.index_scans_enabled() && catalog.covering_scans_enabled()
                && spec.filter.iter().all(query::Predicate::is_immutable)
                && spec.projection.iter().all(|t| t.expression.is_immutable())
                && partition_pairs::ordered_key::candidate(&node);
            let empty_groups = if methods.partitionwise && methods.hash && catalog.partition_aggregation_enabled()
                && target.is_none() && parents.is_empty() && !spec.group_keys.is_empty() {
                partition_pairs::projected::pruned::empty_keys(&node)
            } else {None};
            let partition_full = if methods.partitionwise && target.is_none() && parents.is_empty()
                && (methods.hash || methods.merge && !methods.nested_loop && catalog.sort_enabled()) {
                partition_pairs::projected::Request::choose(&node, &spec)
            } else { None };
            let composite_full = if methods.partitionwise && methods.hash && target.is_none()
                && parents.is_empty() && partition_full.is_none() && spec.filter.is_empty() {
                partition_pairs::projected::multi::Request::choose(&node)
            } else { None };
            let chain = if target.is_none() { point_join::Chain::choose(catalog,&node,&spec)? } else { None };
            let propagated = if target.is_none() && parents.is_empty() && direct.is_none()
                && methods.hash && methods.nested_loop && catalog.index_scans_enabled() {
                dimensions::propagate::Path::choose(&node, &spec, catalog)
            } else { None };
            let dimensions = if target.is_none() && direct.is_none() && chain.is_none() {
                dimensions::Path::choose(catalog, &node, &spec)?
            } else { None };
            let repeated=target.is_none() && spec.filter.is_empty() && lateral_join::repeated(&node,catalog)?;
            let independent = if target.is_none() && parents.is_empty() && methods.nested_loop && spec.filter.len()==1 {
                lateral_join::restrict::request(&node, catalog)?
            } else { None };
            let append_key = if target.is_none() && parents.is_empty() && methods.nested_loop
                && catalog.index_scans_enabled() && spec.filter.is_empty() {
                lateral_join::append_lookup::request(&node, catalog)?
            } else { None };
            let mut lateral_columns = vec![];
            let mut group_columns = Vec::new();
            let eager = if target.is_none() && parents.is_empty() && methods.hash
                && catalog.eager_aggregate_enabled() && !spec.group_keys.is_empty() {
                eager_aggregate::Request::choose(catalog, &node, &spec)?
            } else { None };
            let partition_eager = if methods.partitionwise && methods.hash && target.is_none()
                && parents.is_empty() && catalog.partition_aggregation_enabled()
                && catalog.eager_aggregate_enabled() && spec.group_keys.len() == 1 {
                partition_pairs::eager::Request::choose(&node, &spec)
            } else { None };
            let mut group_join = if methods.partitionwise && methods.hash && target.is_none() && parents.is_empty()
                && !spec.group_keys.is_empty() && spec.group_sets.is_empty() {
                partition_pairs::computed::chain::group::Request::choose(&node,&spec)
            } else { None };
            let reduced_group = methods.partitionwise && methods.hash && target.is_none() && parents.is_empty()
                && catalog.hash_aggregation_enabled() && partition_pairs::grouped::reduced::candidate(&node,&spec);
            let record_merge = methods.partitionwise && methods.merge && !methods.hash && !methods.nested_loop
                && catalog.sort_enabled() && target.is_none() && parents.is_empty() && spec.group_keys.is_empty()
                && partition_pairs::record::candidate(&node,&spec);
            let partition_group = methods.partitionwise && methods.merge && !methods.hash
                && target.is_none() && parents.is_empty() && !spec.group_keys.is_empty()
                && spec.filter.iter().all(query::Predicate::is_immutable)
                && catalog.partition_aggregation_enabled();
            let prefix = if target.is_none() && parents.is_empty() && direct.is_none() && !builder.parallel {
                join_limit::Prefix::choose(catalog, &node, &spec, limit)?
            } else { None };
            let disjunction = if target.is_none() && parents.is_empty() && direct.is_none() {
                or_join::Path::choose(catalog, &node, &spec)?
            } else { None };
            let preserved = if target.is_none() && parents.is_empty() && direct.is_none() && spec.filter.is_empty()
                && catalog.join_methods().nested_loop { dimensions::preserved::request(&node) } else { None };
            let pulled = if target.is_none() && parents.is_empty() && catalog.join_methods().hash
                && catalog.join_methods().nested_loop && !first_row {
                dimensions::projected::Path::choose(&node,&spec.filter)
            } else {None};
            let lookup = if target.is_none() && parents.is_empty() && spec.filter.is_empty()
                && catalog.index_scans_enabled() && catalog.join_methods().nested_loop && !first_row {
                lateral_join::seek::request(&node)
            } else {None};
            let loops = if target.is_none() && parents.is_empty() && direct.is_none() && !first_row {
                dimensions::small_loops(&node, &spec, catalog)?
            } else { None };
            let count_full = target.is_none() && parents.is_empty() && !first_row
                && direct.is_none() && spec.filter.is_empty() && catalog.join_methods().hash
                && multiplicity::cardinality_only(&spec)
                && full_keys::count_candidate(&node, catalog)?;
            let (root, slots, origins) = if let Some(mut quals) = loops {
                spec.filter = std::mem::take(&mut quals.joins);
                if quals.reverse {
                    product::build_reversed(node, &mut spec, catalog, &mut parameters, Some(&quals))?
                } else {
                    dimensions::build_fixed(node, &mut spec, catalog, &mut parameters, Some(quals))?
                }
            } else if let Some(path) = lookup {
                path.build(node,catalog,&mut parameters)?
            } else if let Some(path) = disjunction {
                path.build(node, &mut spec, catalog, &mut parameters)?
            } else if let Some(path)=pulled {
                spec.filter.clear();
                path.build(node,catalog,&mut parameters)?
            } else if let Some(test) = preserved {
                dimensions::preserved::build(node, test, catalog, &mut parameters)?
            } else if let Some(chain) = chain {
                chain.build(node, &mut spec, catalog, &mut parameters)?
            } else if let Some(path) = propagated {
                path.build(node, &mut spec, catalog, &mut parameters)?
            } else if let Some(path) = dimensions {
                path.build(node, &mut spec, catalog, &mut parameters)?
            } else if target.is_none() && parents.is_empty() && direct.is_none() && spec.filter.is_empty()
                && catalog.join_methods().nested_loop && dimensions::optional::eligible(&node) {
                dimensions::optional::build(node, catalog, &mut parameters)?
            } else if target.is_none() && catalog.join_methods().nested_loop && dimensions::fixed(&node, &spec.filter) {
                dimensions::build_fixed(node, &mut spec, catalog, &mut parameters, None)?
            } else if target.is_none() && product::prefer_left_buffer(&node, &spec.filter, catalog)? {
                product::build_reversed(node, &mut spec, catalog, &mut parameters, None)?
            } else if target.is_none() && product::eligible(&node, &spec) {
                let (root, width) = product::build(node, &mut spec, catalog, &mut parameters)?;
                spec.filter.clear();
                (root, vec![vec![0]; width], vec![ColumnOrigin::default(); width])
            } else {
                let startup = (first_row || limit.count == Some(1) && limit.offset == 0)
                    && spec.order.is_empty() && !spec.distinct && spec.group_keys.is_empty()
                    && spec.filter.is_empty() && target.is_none();
                let mut window = window_join::request(&node, &spec, limit, catalog)?;
                let methods = catalog.join_methods();
                let mut path = Vec::new();
                let ordered = !spec.group_keys.is_empty() && spec.group_sets.is_empty() && !spec.hash_group
                    && methods.merge && !methods.hash && !methods.nested_loop && window.is_none();
                let mut access_path = target.is_none().then(|| point_join::access_path(&spec, &node)).flatten();
                if target.is_none() && access_path.is_none() && spec.filter.iter().any(|p| access::can_prefilter(p, RelationIndex(1))) {
                    if let LogicalPlan::Join { left, right, kind: query::JoinKind::Inner, conditions, on_probes, .. } = &node {
                        if conditions.is_empty() && on_probes.is_empty() && matches!(**right, LogicalPlan::Scan { .. })
                            && repeats(catalog, left)? {
                            access_path = Some(point_join::Access::FilteredProduct);
                        }
                    }
                }
                let mut lookups = if target.is_none() && !startup && window.is_none() && !ordered {
                    lookup_order::request(catalog, &node, &spec)?
                } else { None };
                let regroup = methods.nested_loop && target.is_none() && !startup && !ordered
                    && window.is_none() && spec.filter.len()==1 && spec.group_keys.is_empty()
                    && matches!(&node,LogicalPlan::Join {right,..}
                        if matches!(&**right,LogicalPlan::Inline { lateral:true,.. }));
                let mut foreign = if target.is_none() && !startup && parents.is_empty()
                    && window.is_none() && !ordered && lookups.is_none() && methods.hash {
                    foreign_join::estimate(catalog, &node, &spec)?
                } else { None };
                let mut indexed = if target.is_none() && parents.is_empty() && !startup
                    && window.is_none() && lookups.is_none() && methods.nested_loop
                    && !catalog.seqscan_enabled() && catalog.index_scans_enabled() && !methods.hash && !methods.merge {
                    indexed_branch::request(&node, &spec)
                } else { None };
                let mut paired = if target.is_none() && parents.is_empty() && !startup
                    && window.is_none() && lookups.is_none() && indexed.is_none() && methods.nested_loop
                    && !methods.hash && !methods.merge {
                    unique_pairs::paired::request(catalog, &node, &spec)
                } else { None };
                let mut range = if target.is_none() && parents.is_empty() && !startup && methods.nested_loop
                    && catalog.index_scans_enabled() && window.is_none() && !ordered {
                    derived_probe::RangeProbe::request(&spec, &node)
                } else { None };
                let mut aggregate_columns = Vec::new();
                let aggregate_lookup = target.is_none() && parents.is_empty() && !startup
                    && methods.nested_loop && catalog.index_scans_enabled() && window.is_none()
                    && lateral_join::aggregate_lookup::candidate(&node, &spec);
                let mut computed_columns = Vec::new();
                let computed = target.is_none() && parents.is_empty() && !startup && window.is_none()
                    && !ordered && !methods.hash && methods.merge && catalog.sort_enabled()
                    && lateral_join::computed::eligible(&spec);
                let global = if methods.partitionwise && target.is_none() && parents.is_empty()
                    && !startup && window.is_none() && !ordered && !regroup && !aggregate_lookup {
                    partition_pairs::global::Request::choose(catalog, &node, &spec)
                } else { None };
                let mut empty_side = if methods.partitionwise && methods.hash && target.is_none()
                    && parents.is_empty() && !startup && window.is_none() && !ordered {
                    partition_pairs::projected::empty::Request::choose(&node, &spec)
                } else { None };
                let fractional = if methods.partitionwise && target.is_none() && parents.is_empty()
                    && methods.nested_loop && window.is_none() && !ordered && !aggregate_lookup && !regroup {
                    partition_pairs::fractional::Request::choose(&node, &spec, limit)
                } else { None };
                let mut partitions = if methods.partitionwise && target.is_none() && parents.is_empty() && !startup
                    && methods.hash && window.is_none() && !ordered && !aggregate_lookup && !regroup {
                    partition_pairs::Path::request(&node, &spec)
                } else { None };
                let mut levels = if methods.partitionwise && target.is_none() && parents.is_empty()
                    && !startup && methods.hash && window.is_none() && !ordered && !aggregate_lookup
                    && !regroup && empty_side.is_none() {
                    partition_pairs::projected::levels::Request::choose(&node, &spec)
                } else { None };
                let mut expression_pairs = if partitions.is_none() && methods.partitionwise && methods.hash
                    && target.is_none() && parents.is_empty() && !startup && window.is_none() && !ordered {
                    partition_pairs::computed::Request::choose(&node, &spec)
                } else { None };
                let mut expression_chain = if expression_pairs.is_none() && partitions.is_none()
                    && methods.partitionwise && (methods.hash || methods.merge && !methods.nested_loop && catalog.sort_enabled())
                    && target.is_none() && parents.is_empty() && !startup && window.is_none() && !ordered {
                    partition_pairs::computed::chain::Request::choose(&node, &spec)
                } else { None };
                let mut fractional_columns = Vec::new();
                let columns = lookups.as_mut().map(|p| &mut p.columns)
                    .or_else(|| foreign.as_mut().map(|p| &mut p.columns))
                    .or_else(|| indexed.as_mut().map(|p| &mut p.columns))
                    .or_else(|| paired.as_mut().map(|p| &mut p.columns))
                    .or_else(|| regroup.then_some(&mut lateral_columns))
                    .or_else(|| computed.then_some(&mut computed_columns))
                    .or_else(|| range.as_mut().map(|p| &mut p.columns))
                    .or_else(|| aggregate_lookup.then_some(&mut aggregate_columns))
                    .or_else(|| empty_side.as_mut().map(|p| &mut p.columns))
                    .or_else(|| partitions.as_mut().map(|p| &mut p.columns))
                    .or_else(|| levels.as_mut().map(|p| &mut p.columns))
                    .or_else(|| expression_pairs.as_mut().map(|p| &mut p.columns))
                    .or_else(|| expression_chain.as_mut().map(|p| &mut p.columns))
                    .or_else(|| fractional.is_some().then_some(&mut fractional_columns))
                    .or_else(|| group_join.as_mut().map(|p| &mut p.columns))
                    .or_else(|| full_chain.then_some(&mut full_columns))
                    .or_else(|| (record_merge || partition_group || reduced_group).then_some(&mut group_columns))
                    .or_else(|| (external.is_some() || ordered_key || matches!(partition_probe,Some(partition_pairs::probe::Input::Pair(..))))
                        .then_some(&mut probe_columns));
                // A false join can be replaced by a gate before the final
                // projection is bound. Retain the pre-pruning slot order.
                let mut original = Vec::new();
                let request = JoinRequest {
                    preceding: &[],
                    output_columns: Some(columns.unwrap_or(&mut original)),
                    first_row: startup,
                    grouped: !spec.group_keys.is_empty(),
                    window: window.as_mut(),
                    merge_order: ordered.then_some(&mut path),
                    access_path,
                };
                let mut result = join_tree(node, &[], &mut spec.filter, catalog, &mut parameters, request)?;
                if !original.is_empty() {
                    result.0.output = std::sync::Arc::new(sql_types::RowLayout::new(original));
                }
                if let Some(range) = range {
                    range.apply(catalog, &mut result.0, &result.1)?;
                }
                if let Some(lookups) = lookups {
                    lookups.apply(catalog, &mut result.0, &result.1)?;
                }
                if let Some(path) = paired {
                    path.apply(catalog, &mut result.0, &result.1)?;
                }
                if let Some(path) = indexed {
                    path.apply(catalog, &mut result.0, &result.1, &mut spec.filter)?;
                }
                if let Some(path) = foreign {
                    path.apply(&mut result.0, &result.1);
                }
                if !aggregate_columns.is_empty() {
                    lateral_join::aggregate_lookup::apply(catalog, &mut result.0, &result.1, aggregate_columns, &mut spec)?;
                }
                if !computed_columns.is_empty() && spec.filter.is_empty() {
                    lateral_join::computed::apply(catalog, &mut result.0, &result.1, computed_columns, &spec)?;
                }
                if let Some(path) = empty_side {
                    path.apply(catalog, &mut result.0, &result.1, &mut spec)?;
                }
                if let Some(request) = fractional {
                    let layout = partitions.as_ref().map(|p| &p.columns)
                        .or_else(|| levels.as_ref().map(|p| &p.columns)).unwrap_or(&fractional_columns);
                    if request.apply(catalog, &mut result.0, &result.1, layout, &mut spec)? {
                        levels = None;
                        partitions = None;
                        expression_pairs = None;
                        expression_chain = None;
                    }
                }
                if let Some(mut path) = levels {
                    let columns = std::mem::take(&mut path.columns);
                    let layout = partitions.as_ref().map(|p| &p.columns).unwrap_or(&columns);
                    if path.apply(catalog, &mut result.0, &result.1, layout, &mut spec)? {
                        partitions = None;
                    }
                }
                if let Some(path) = partitions {
                    path.apply(catalog, &mut result.0, &result.1, &mut spec)?;
                }
                if let Some(path) = expression_pairs {
                    path.apply(catalog, &mut result.0, &result.1, &mut spec)?;
                }
                if let Some(path) = expression_chain {
                    path.apply(catalog, &mut result.0, &result.1, &mut spec)?;
                }
                if let Some(request) = global {
                    request.apply(catalog, &mut result.0, &result.1, &mut spec)?;
                }
                if !path.is_empty() { grouping::merge_order(&mut spec, path); }
                spec.window_presorted = window.is_some_and(|request| request.ordered);
                result
            };
            let mut root = if let Some(path) = direct {
                path.apply(catalog, root, &slots)?
            } else { root };
            let mut buffered_range = false;
            if target.is_none() && !spec.window_presorted {
                if catalog.join_methods().hash && spec.filter.is_empty() {
                    lateral_join::reduce(&mut root, &slots, repeated,
                        |old, new| catalog.rebind_function(old, new))?;
                    if catalog.join_methods().nested_loop {
                        lateral_join::projected::reduce(catalog, &mut root, &slots)?;
                    }
                }
                if catalog.join_methods().nested_loop && spec.filter.is_empty() && !first_row && limit.count.is_none() {
                    lateral_join::gates::flatten(&mut root,&slots);
                }
                if catalog.memoize_enabled() && parents.is_empty() {
                    memoize::forwarded_group(&mut root, &slots);
                }
                if buffer_range && lateral_join::range::cacheable(&root, catalog)? {
                    buffered_range = lateral_join::range::apply(&mut root, &slots, &mut spec.filter).is_some();
                }
                lateral_join::scan_equality(&mut root,&slots);
                lateral_join::function_filter(&mut root, &slots, &mut spec.filter,
                    |old, new| catalog.rebind_function(old, new));
                values_join::filter_probe(&mut root, &slots, &mut spec.filter)?;
                if count_full && spec.filter.is_empty() {
                    full_keys::compact_count(&mut root, &slots);
                }
                multiplicity::compact(catalog,&mut root,&slots,&mut spec)?;
                lateral_join::unit::postpone(&mut root, &slots);
                lateral_join::qualify::empty(&mut root, |gate, input, projection| {
                    catalog.observe_empty_join(gate, input, Some(projection));
                });
                reduce::discard_empty_join(&mut root, |gate, input| catalog.observe_empty_join(gate, input, None));
                if slots.len() == 2 && parents.is_empty() {
                    single_row::discard_unit(&mut root, &spec.filter);
                }
            }
            if methods.partitionwise && methods.nested_loop && target.is_none() && parents.is_empty() {
                lateral_join::partitions::apply(catalog, &mut root, &slots)?;
            }
            if target.is_none() && catalog.join_methods().merge && catalog.sort_enabled() {
                merge_group::ordered_sets(&mut root, &slots, &mut spec);
            }
            if let Some(prefix) = prefix {
                prefix.apply(catalog, &mut root)?;
            }
            let unlocked = target.is_none();
            bind_lock(&mut spec, target, &origins, &slots)?;
            let bindings = PhysicalExprBuilder::join(slots.iter().map(Vec::as_slice).collect());
            let mut plan = builder::project_query(spec, bindings, root, limit)?;
            if buffered_range {
                lateral_join::range::compose(&mut plan.plan.root);
            }
            if unlocked && parents.is_empty() && methods.partitionwise && methods.nested_loop
                && catalog.index_scans_enabled() {
                lateral_join::partitions::count(catalog, &mut plan.plan.root, &slots)?;
            }
            if let Some(ids) = external {
                partition_pairs::external::apply(catalog, &mut plan.plan.root, &slots, &probe_columns, ids)?;
            }
            if ordered_key {
                partition_pairs::ordered_key::apply(catalog, &mut plan.plan.root, &slots, &probe_columns)?;
            }
            match partition_probe {
                Some(partition_pairs::probe::Input::Single) =>
                    partition_pairs::probe::apply(catalog, &mut plan.plan.root, &slots)?,
                Some(partition_pairs::probe::Input::Pair(x,y)) =>
                    partition_pairs::nested::apply(catalog, &mut plan.plan.root, &slots, &probe_columns, (x,y))?,
                None => {}
            }
            if let Some(request)=group_join {
                request.apply(catalog,&mut plan.plan.root,&slots)?;
            }
            if !full_columns.is_empty() {
                partition_pairs::full_chain::apply(catalog, &mut plan.plan.root, &slots, &full_columns)?;
            }
            if reduced_group && !group_columns.is_empty() {
                partition_pairs::grouped::reduced::apply(catalog,&mut plan.plan,&slots,&group_columns)?;
            } else if record_merge && !group_columns.is_empty() {
                partition_pairs::record::apply(catalog,&mut plan.plan.root,&slots,&group_columns)?;
            } else if !group_columns.is_empty() {
                partition_pairs::grouped::apply(catalog, &mut plan.plan.root, &slots, &group_columns)?;
            }
            if let Some(widths) = local_widths {
                lateral_join::independent::apply(catalog, &mut plan.plan.root, &slots, widths)?;
            }
            if let Some(fixed) = empty_groups {
                partition_pairs::projected::pruned::empty(catalog, &mut plan.plan.root, &fixed);
            } else if let Some(request) = partition_full {
                if !methods.hash || !catalog.partition_aggregation_enabled()
                    || !request.grouped(catalog, &mut plan.plan)? {
                    request.apply(catalog, &mut plan.plan.root)?;
                }
            } else if let Some(request) = composite_full {
                request.apply(catalog, &mut plan.plan.root)?;
            }
            if let Some(request) = partition_eager {
                request.apply(catalog, &mut plan.plan.root, &slots)?;
            }
            if let Some(request) = eager {
                request.apply(catalog, &mut plan.plan.root, &slots);
            }
            if unlocked && parents.is_empty() && methods.merge && !methods.nested_loop && !methods.hash {
                if catalog.eager_aggregate_enabled() {
                    merge_group::count_runs(catalog, &mut plan.plan.root, &slots)?;
                }
            }
            if unlocked && parents.is_empty() && methods.partitionwise && catalog.partition_aggregation_enabled() {
                partition_pairs::grouped::local::apply(&mut plan.plan.root, catalog.hash_aggregation_enabled());
            }
            dimensions::nullable::apply(&mut plan.plan.root,&slots,&lateral_columns);
            if unlocked {
                if parents.is_empty() && methods.nested_loop && !methods.hash && !methods.merge {
                    lateral_join::filtered::buffer_key(&mut plan.plan, &slots);
                }
                if let Some(path) = independent {
                    lateral_join::restrict::apply(&mut plan.plan.root, path);
                }
                if let Some(key) = append_key {
                    lateral_join::append_lookup::apply(&mut plan.plan.root, catalog, key)?;
                }
                lateral_join::unit::filter_driver(&mut plan.plan.root, &slots);
                lateral_join::unit::reuse(&mut plan.plan.root, &slots, &lateral_columns);
                lateral_join::parameter_gate::apply(&mut plan.plan.root, &slots, &lateral_columns);
                lateral_join::append::filter(&mut plan.plan.root, &slots);
                if let Some(keys) = filtered {
                    lateral_join::filtered::apply(&mut plan.plan.root, &slots, &keys, catalog)?;
                }
                lateral_join::value_probe::apply(&mut plan.plan.root, &slots, catalog)?;
                lateral_join::group_forward(&mut plan.plan.root, &slots, catalog.join_methods().hash);
            }
            memoize::reject_missing(&mut plan.plan.root, &slots, catalog.memoize_enabled());
            if let Some(strategy) = ordered_series {
                series_order::apply(&mut plan.plan.root, &slots, strategy);
            }
            plan.parameter_types.extend(parameters);
            Ok((plan, ColumnOrigins::Relations(origins)))
        }
        LogicalPlan::Set { branches, operator, values } => {
            let mut parameters = std::collections::BTreeMap::new();
            let mut children = Vec::new();
            let output =
                spec.projection.iter().map(|t| builder::output_column(&t.expression)).collect::<Result<Vec<_>, _>>()?;
            use sql_types::query::SetOperator;
            let convert = operator == SetOperator::UnionAll && spec.projection.iter()
                .any(|column| !matches!(column.expression, query::Expr::OutputRef { .. }));
            if operator != SetOperator::UnionAll && catalog.hash_aggregation_enabled() {
                spec.hash_record = hashable_records(catalog, output.iter()
                    .filter(|c| c.sql_type.is_composite()).map(|c| c.sql_type.oid()))?;
            }
            let hashable = !output.is_empty() && (catalog.hash_aggregation_enabled()
                || output.iter().any(|c| c.sql_type.oid() == sql_types::Oid::XID))
                && output.iter().all(|c| physical_plan::hashable_group_column(&c.sql_type)
                    || spec.hash_record && c.sql_type.is_composite()
                    || !matches!(operator, SetOperator::Union | SetOperator::UnionAll)
                        && c.sql_type.builtin() == Some(sql_types::Oid::NAME));
            use query::SetBranchExecution::{Read, Empty, Pruned};
            let live = branches.iter().filter(|(_, state)| *state != Pruned).count();
            if operator == SetOperator::Union && hashable {
                spec.hash_distinct = spec.order.is_empty() || live == 1;
                if live > 1 && catalog.sort_enabled() && set_cost::small_constant_union(&branches) {
                    spec.hash_distinct = false;
                }
                if live == 1 && catalog.sort_enabled() {
                    // A constant-false branch can be the only remaining
                    // input. Only a real scan has a group estimate to cost.
                    if let Some((child, _)) = branches.iter().find(|(_, state)| *state == Read) {
                        if set_cost::prefer_unique(child, catalog)? {
                            spec.hash_distinct = false;
                        }
                    }
                }
            }
            if live == 0 {
                spec.distinct = false;
            }
            let merge_union = !output.is_empty() && operator == SetOperator::Union && !hashable && spec.order.is_empty()
                && live == 2 && branches.iter().filter(|(_, state)| *state != Pruned).all(|(branch, _)| matches!(branch,
                    LogicalPlan::Project { input, .. } if matches!(**input, LogicalPlan::Scan { .. })));
            let union_order = if !convert && !values && live > 1 && !spec.order.is_empty()
                && matches!(operator, SetOperator::Union | SetOperator::UnionAll) && catalog.index_scans_enabled()
                && spec.order.iter().all(|key| key.comparison == Default::default())
                && branches.iter().all(|(branch, state)| *state == Read && matches!(branch,
                    LogicalPlan::Project { columns, input, .. } if matches!(&**input,
                        LogicalPlan::Scan { table, lock: None, .. } if table.index_hints.is_none()
                            && table.sampling.is_none() && table.snapshot.is_none())
                        && columns.len() == output.len() && columns.iter().all(|item| matches!(item.expression, query::Expr::Column(_)))))
            {
                builder::set_order(&spec, output.len())?
            } else { Vec::new() };
            let sorted = merge_union || (live == 2 && !output.is_empty() && !hashable && !matches!(operator, SetOperator::Union | SetOperator::UnionAll));
            let keys = || (0..output.len()).map(|i| physical_plan::SortKey {
                comparison: sql_types::query::SortComparison::Default,
                slot: InputSlot(i), descending: false, nulls_first: false,
            }).collect::<Vec<_>>();
            for (branch, state) in branches {
                // Request a compatible index order on plain projections.
                // A branch with its own ORDER BY or LIMIT is sorted only
                // after its own semantics have been applied.
                let requested = if !union_order.is_empty() {
                    let LogicalPlan::Project { columns, .. } = &branch else { unreachable!() };
                    Some(union_order.iter().map(|key| {
                        let column = columns.get(key.slot.0).ok_or(Unsupported)?;
                        Ok::<_, Unsupported>(query::SortKey {
                            comparison: key.comparison, expression: column.expression.clone(),
                            descending: key.descending, nulls_first: key.nulls_first,
                        })
                    }).collect::<Result<Vec<_>, _>>()?)
                } else if sorted {
                    match &branch {
                        LogicalPlan::Project { columns, input, .. } if matches!(**input, LogicalPlan::Scan { .. } | LogicalPlan::Filter { .. })
                            && columns.iter().all(|c| matches!(c.expression, query::Expr::Column(_))) =>
                            Some(columns.iter().map(|c| query::SortKey {
                                comparison: sql_types::query::SortComparison::Default,
                                expression: c.expression.clone(), descending: false, nulls_first: false,
                            }).collect()),
                        _ => None,
                    }
                } else { None };
                let ordered = requested.is_some();
                let branch = match requested {
                    Some(keys) => LogicalPlan::Order { input: Box::new(branch), keys },
                    None => branch,
                };
                let startup = operator == SetOperator::UnionAll && spec.order.is_empty()
                    && limit.count == Some(1) && limit.offset == 0;
                // A bounded UNION ALL can stop before reading both inputs.
                let full_input = operator != SetOperator::UnionAll || limit.count.is_none();
                let (mut child, _) = PhysicalPlanBuilder::new(catalog, false)
                    .build_input(branch, parents, full_input, startup)?;
                if sorted && !ordered {
                    child.plan.root = Operator::draft(OperatorKind::Sort {
                        input: Box::new(child.plan.root), presorted: 0, window_order: false, keys: keys(),
                        input_layout: std::sync::Arc::new(child.plan.output.clone()),
                    });
                }
                if child.output_columns.len() != spec.projection.len()
                    || state == Read && child.output_columns.iter().zip(&spec.projection).enumerate()
                        .any(|(slot, (a, b))| {
                            // A cast above Append consumes the old type at
                            // this slot. Validate every live branch against it.
                            let required = if convert {
                                let mut expr = &b.expression;
                                while let query::Expr::Call { operands, .. } = expr {
                                    let [input] = operands.as_ref() else { return true };
                                    expr = input;
                                }
                                let query::Expr::OutputRef { index, return_type, .. } = expr else { return true };
                                if index.0 != slot { return true; }
                                return_type
                            } else { &b.sql_type };
                            !matches!(a.expression, query::Expr::Null) && &a.sql_type != required
                        })
                {
                    return Err(Unsupported.into());
                }
                // Bind even discarded inputs so their parameters, privileges
                // and catalog handles remain part of the statement.
                parameters.extend(child.parameter_types);
                match state {
                    Read => children.push(child.plan.root),
                    Empty => children.push(Operator {
                        output: std::sync::Arc::new(child.plan.output),
                        kind: OperatorKind::Values { rows: Vec::new() },
                    }),
                    Pruned => {}
                }
            }
            let input = match operator {
                _ if live == 0 => Operator {
                    output: std::sync::Arc::new(sql_types::RowLayout::new(output.clone())),
                    kind: OperatorKind::Values { rows: Vec::new() },
                },
                _ if live == 1 => children.pop().ok_or(Unsupported)?,
                _ if !union_order.is_empty() => ordered_union::combine(children, &union_order, &output),
                SetOperator::Union if merge_union => Operator::draft(OperatorKind::MergeAppend {
                    children: Box::new(children.try_into().map_err(|_| Unsupported)?),
                    input_layout: std::sync::Arc::new(sql_types::RowLayout::new(output.clone())), keys: keys(),
                }),
                SetOperator::UnionAll if values => Operator::draft(OperatorKind::ValueRows { children }),
                SetOperator::Union | SetOperator::UnionAll => Operator::draft(OperatorKind::Append { children }),
                _ => builder::set_groups(children, &output, operator, hashable)?,
            };
            let input = if convert {
                builder::project_set_output(&spec, input, &output)?
            } else { input };
            Ok((
                builder::finish_set(spec, input, output, limit, parameters)?,
                ColumnOrigins::Relations(Vec::new()),
            ))
        }
        _ => Err(Unsupported.into()),
    }
}

/// A plain ORDER BY can reuse only a consecutive leading sequence. DISTINCT
/// ON also allows permutations within its group keys, before any tie breaker.
fn ordered_subquery<C: PlanCatalog>(
    node: &mut LogicalPlan<'_>, spec: &mut ProjectionSpec<'_>, limit: crate::RowLimit, catalog: &C,
) -> Result<(), C::Error> {
    use query::{ColumnRef, Expr};
    grouping::derived_path(node, spec);
    if spec.order.is_empty() || !spec.group_keys.is_empty() || !spec.group_sets.is_empty()
        || !spec.having.is_empty() || spec.distinct && (spec.distinct_on == 0 || !spec.filter.is_empty())
        || spec.projection.iter().any(|item| item.expression.contains_aggregate() || item.expression.contains_window())
    { return Ok(()); }
    let LogicalPlan::Inline { input, lateral: false, .. } = node else { return Ok(()) };
    let source = match input.as_mut() {
        LogicalPlan::Limit { input, .. } | LogicalPlan::Page { input, .. } if !spec.distinct => input.as_mut(),
        input => input,
    };
    let LogicalPlan::Order { input, keys } = source else { return Ok(()) };
    let LogicalPlan::Project { columns, final_outputs, input: child, .. } = input.as_mut() else { return Ok(()) };
    let slot = |expr: &Expr| {
        let Expr::Column(ColumnRef::Column(var)) = expr else { return None };
        match var.identity {
            query::ColumnIdentity::Output(index) => Some(index.0),
            _ => usize::try_from(var.catalog_id()?.0).ok()?.checked_sub(1),
        }
    };
    if !spec.distinct {
        for (position, (outer, inner)) in spec.order.iter().zip(keys.iter()).enumerate() {
            let Some(index) = crate::key_output(columns, &inner.expression) else { break };
            let projected = match &outer.expression {
                Expr::OutputRef { index, .. } => spec.projection.get(index.0).and_then(|t| slot(&t.expression)),
                expr => slot(expr),
            };
            if projected != Some(index) || outer.comparison != inner.comparison
                || outer.descending != inner.descending || outer.nulls_first != inner.nulls_first
            { break; }
            spec.input_order.push(position);
        }
        // WITH TIES can need a hidden key until the last peer. Keep the
        // original sort layout when the output alone cannot describe it.
        if spec.input_order.len() == spec.order.len() {
            if spec.order.iter().any(|key| crate::key_output(&spec.projection, &key.expression).is_none()) {
                spec.input_order.clear();
            }
        } else if !spec.incremental_sort {
            spec.input_order.clear();
        } else if spec.input_order.len() == 1 && catalog.sort_enabled() && spec.filter.is_empty() {
            if let Some(key) = crate::key_output(columns, &keys[0].expression) {
                if !scan_cost::prefer_incremental_sort(child, &columns[key].expression, limit, catalog)? {
                    spec.input_order.clear();
                }
            }
        }
        return Ok(());
    }
    let Some(projected) = spec.projection.iter().map(|item| slot(&item.expression))
        .collect::<Option<Vec<_>>>() else { return Ok(()) };
    let Some(order) = spec.order.iter().map(|key| match &key.expression {
        Expr::OutputRef { index, .. } => projected.get(index.0).copied(),
        expr => slot(expr),
    }).collect::<Option<Vec<_>>>() else { return Ok(()) };
    let Some(inner) = keys.iter().map(|key| crate::key_output(columns, &key.expression))
        .collect::<Option<Vec<_>>>() else { return Ok(()) };
    for (key, &slot) in keys.iter().zip(&inner) {
        let Some(i) = order[..spec.distinct_on].iter().position(|&n| n == slot) else { break };
        let outer = &spec.order[i];
        if outer.comparison != key.comparison || outer.descending != key.descending || outer.nulls_first != key.nulls_first
            || spec.input_order.contains(&i) { break; }
        spec.input_order.push(i);
    }
    // A simple projection can discard an unused suffix without renumbering
    // Vars. Retain every column required by either ordering.
    if !spec.input_order.is_empty() && columns.iter().all(|c| matches!(c.expression, Expr::Column(_))) {
        if let Some(&last) = projected.iter().chain(&order).chain(&inner).max() {
            columns.truncate(last + 1);
            final_outputs.retain(|&i| i <= last);
        }
    }
    Ok(())
}

fn scan<C: PlanCatalog>(
    spec: &mut ProjectionSpec<'_>,
    relation: RelationIndex,
    source: &RelationRef<'_>,
    input: &mut ScanTable<C::Table>,
    catalog: &mut C,
    parallel: bool,
    limit: crate::RowLimit,
) -> Result<AccessStrategy<C::Index>, C::Error> {
    let hint = source.index_hints.as_ref();
    if hint.is_some_and(|h| h.multiple) {
        return Err(Unsupported.into());
    }
    let matched = access::match_predicate(&spec.filter);
    if matched.is_some() && (hint.is_some() || parallel || spec.distinct) {
        return Err(Unsupported.into());
    }
    if let Some((column, search)) = matched {
        if !input.fulltext {
            return Err(Unsupported.into());
        }
        let matched = FulltextMatch {
            column,
            search: search.into(),
        };
        let access = access::fulltext_search(
            matched,
            &spec.projection,
            relation,
            catalog.fulltext(&input.handle)?,
        )?;
        spec.filter.clear();
        return Ok(access);
    }
    if !input.ordinary {
        return Err(Unsupported.into());
    }
    catalog.require_base(&input.handle)?;
    if hint.is_none() && !parallel && spec.lock.is_none() && catalog.index_scans_enabled() {
        if limit.count.is_none() && limit.offset == 0 {
            if let Some(path) = or_join::scan(catalog, source, &input.handle, &spec.filter)? {
                return Ok(path);
            }
        }
        if let Some(path) = point_join::covered_lookup(catalog, input, spec)? {
            return Ok(path);
        }
    }
    if spec.set_member && hint.is_none() && !parallel && spec.lock.is_none() && catalog.index_scans_enabled() {
        if let Some(path) = covering::set_input(spec, source, input, catalog)? {
            return Ok(path);
        }
    }
    if hint.is_none() && !parallel && !catalog.hash_aggregation_enabled() && catalog.index_scans_enabled() {
        if let Some(path) = grouping::indexed_path(&input.handle, source, catalog, spec)? {
            return Ok(path);
        }
    }
    // A covering index ordered by the entire group key can feed the
    // streaming aggregate and also satisfy the final ordering.
    if hint.is_none() && !parallel && spec.filter.is_empty() && spec.lock.is_none()
        && !spec.distinct && !spec.order.is_empty() && spec.group_keys.len() == spec.order.len()
        && spec.group_sets.is_empty() && spec.having.is_empty() && catalog.index_scans_enabled()
    {
        use query::{ColumnRef, Expr};
        let column = |expr: &Expr| {
            let value = match expr {
                Expr::OutputRef { index, .. } => &spec.projection.get(index.0)?.expression,
                value => value,
            };
            let Expr::Column(ColumnRef::Column(var)) = value else { return None };
            Some(var.catalog_id()?.0)
        };
        let keys = spec.group_keys.iter().zip(&spec.order).map(|(group, order)| {
            let id = column(&group.expression)?;
            (order.comparison == sql_types::query::SortComparison::Default
                && !order.descending && !order.nulls_first && column(&order.expression) == Some(id)).then_some(id)
        }).collect::<Option<Vec<_>>>();
        if let Some(keys) = keys {
            let mut required = keys.iter().copied().collect::<std::collections::BTreeSet<_>>();
            let mut simple = true;
            for target in &spec.projection {
                simple &= covering::supported(&target.expression);
                target.expression.read_columns(&mut required);
                target.expression.visit_group_inputs(&[], &mut |expr| {
                    if let Expr::Aggregate(agg) = expr {
                        simple &= !agg.distinct && agg.order.is_empty();
                    }
                });
            }
            let required = required.into_iter().collect::<Vec<_>>();
            if let Some(path) = catalog.distinct_index(&input.handle, &keys, &required)?
                .filter(|path| simple && !path.fetch_heap && path.positions.iter().copied().eq(0..keys.len()))
            {
                spec.input_order = path.positions;
                let key = physical_plan::TupleSearch {
                    heap: None, bound: Vec::new(), comparison: query::Comparison::Eq, bitmap: false,
                };
                return Ok(AccessStrategy::Index { storage: path.storage, value: physical_plan::IndexSearch::Tuple(key) });
            }
        }
    }
    // Row-independent expressions still have to be evaluated once per row.
    // A complete secondary index can supply the row stream without the heap.
    if hint.is_none() && !parallel && spec.distinct && spec.order.is_empty()
        && spec.lock.is_none() && spec.filter.is_empty() && spec.group_keys.is_empty()
        && spec.group_sets.is_empty() && spec.having.is_empty() && catalog.index_scans_enabled()
        && spec.projection.iter().all(|item| matches!(&item.expression,
            query::Expr::Call { sql: Some(_), .. } if !item.expression.references_input()))
    {
        if let Some(path) = catalog.distinct_index(&input.handle, &[], &[])? {
            let key = physical_plan::TupleSearch {
                heap: None, bound: Vec::new(), comparison: query::Comparison::Eq, bitmap: false,
            };
            return Ok(AccessStrategy::Index { storage: path.storage, value: physical_plan::IndexSearch::Tuple(key) });
        }
    }
    if hint.is_none() && !parallel && spec.filter.is_empty() && spec.lock.is_none()
        && !spec.order.is_empty() && (!spec.distinct || spec.distinct_on == spec.order.len())
        && spec.group_keys.is_empty() && spec.group_sets.is_empty() && spec.having.is_empty()
        && catalog.index_scans_enabled()
    {
        use query::{ColumnRef, Expr};
        let column = |expr: &Expr| {
            let Expr::Column(ColumnRef::Column(var)) = expr else { return None };
            Some(var.catalog_id()?.0)
        };
        let window = spec.projection.iter().any(|item| matches!(item.expression, Expr::Window(_)))
            && spec.projection.iter().all(|item| matches!(item.expression, Expr::Window(_) | Expr::Column(_)));
        let deferred_set = spec.distinct_on > 0 && spec.final_outputs.iter().any(|&i|
            spec.projection[i].expression.contains_set_returning_call());
        let projected = if window || deferred_set {
            // A window or deferred set needs its argument columns even
            // when they do not appear as ordinary output columns.
            let mut required = std::collections::BTreeSet::new();
            for item in &spec.projection {
                item.expression.read_columns(&mut required);
            }
            for key in &spec.order {
                key.expression.read_columns(&mut required);
            }
            spec.projection.iter().all(|item| covering::supported(&item.expression))
                .then(|| required.into_iter().collect())
        } else {
            spec.projection.iter().map(|item| column(&item.expression)).collect::<Option<Vec<_>>>()
        };
        let keys = spec.order.iter().map_while(|key| {
            if key.comparison != sql_types::query::SortComparison::Default
                || key.descending || key.nulls_first { return None; }
            match &key.expression {
                Expr::OutputRef { index, .. } => column(&spec.projection.get(index.0)?.expression),
                expr => column(expr),
            }
        }).collect::<Vec<_>>();
        let suffix = &spec.order[keys.len()..];
        let sortable = suffix.is_empty() || (spec.incremental_sort && !spec.distinct && !window
            && suffix.iter().all(|key| matches!(key.expression, Expr::OutputRef { .. } | Expr::Column(_))));
        if let Some(mut projected) = projected.filter(|_| sortable && !keys.is_empty()) {
            // A partial index must still supply any hidden ORDER BY suffix.
            projected.extend(spec.order.iter().filter_map(|key| column(&key.expression)));
            if let Some(path) = catalog.distinct_index(&input.handle, &keys, &projected)?
                .filter(|path| spec.distinct || path.positions.iter().copied().eq(0..path.positions.len()))
            {
                let storage = path.storage;
                spec.input_order = path.positions;
                let key = physical_plan::TupleSearch {
                    heap: path.fetch_heap.then_some(physical_plan::HeapFetch::Ordered),
                    bound: Vec::new(), comparison: query::Comparison::Eq, bitmap: false,
                };
                return Ok(AccessStrategy::Index { storage, value: physical_plan::IndexSearch::Tuple(key) });
            }
        }
    }
    if hint.is_none() && !parallel && (spec.filter.is_empty() || limit.count == Some(1)) && spec.lock.is_none()
        && !spec.distinct && spec.group_keys.is_empty() && spec.group_sets.is_empty()
        && spec.having.is_empty() && !spec.order.is_empty() && catalog.index_scans_enabled()
        && spec.projection.iter().enumerate().all(|(i, item)| {
            matches!(&item.expression, query::Expr::Column(query::ColumnRef::Column(var))
                if var.column_type.sql_type.oid() != sql_types::Oid::XID)
                || (limit.count.is_some() && spec.final_outputs.contains(&i))
        })
    {
        use query::{ColumnRef, Expr};
        let order = spec.order.iter().map(|key| {
            if key.descending || key.nulls_first || key.comparison != Default::default() { return None; }
            let expression = match &key.expression {
                Expr::OutputRef { index, .. } => &spec.projection.get(index.0)?.expression,
                expr => expr,
            };
            let Expr::Column(ColumnRef::Column(var)) = expression else { return None };
            Some(var.catalog_id()?.0)
        }).collect::<Option<Vec<_>>>();
        if let Some(order) = order {
            // A short prefix can justify ordered heap fetches even when
            // the index does not cover all projected columns.
            let bounded = if let Some(count) = limit.count {
                let rows = catalog.estimated_rows(source)?.unwrap_or(1000.);
                (limit.offset.saturating_add(count) as f32) < rows / 10.
            } else { false };
            if let Some((storage, key)) = catalog.tuple_index(&input.handle, &mut spec.filter, None, &order, bounded)? {
                spec.input_order = (0..order.len()).collect();
                return Ok(AccessStrategy::Index { storage, value: physical_plan::IndexSearch::Tuple(key) });
            }
        }
    }
    if hint.is_none() && !spec.filter.is_empty() {
        if input.origin.primary_key.is_none() && !input.origin.row_key.is_empty()
            && spec.lock.is_none() && spec.filter.iter().any(|p| p.uses_parameter())
            && catalog.index_scans_enabled()
        {
            let columns = input.origin.row_key.iter().map(|(id, ty)| (*id, ty));
            if let Some(args) = access::point_arguments(&spec.filter, columns) {
                if args.iter().any(|arg| matches!(arg, physical_plan::KeyArgument::Parameter(_))) {
                    return Ok(AccessStrategy::Point(args));
                }
            }
        }
        if !catalog.index_scans_enabled() && !parallel && spec.lock.is_none()
            && source.sampling.is_none() && source.snapshot.is_none()
        {
            if let Some(paths) = bitmap_join::disjunction(catalog, &input.handle, &spec.filter)? {
                return Ok(AccessStrategy::BitmapOr(paths));
            }
        }
        let output = if !parallel && spec.lock.is_none() && !source.returning_image
            && source.sampling.is_none() && source.snapshot.is_none() && catalog.index_scans_enabled()
        {
            covering::scan_columns(spec)
        } else { None };
        if let Some((storage, key)) = catalog.tuple_index(
            &input.handle, &mut spec.filter, output.as_deref(), &[], false,
        )? {
            return Ok(AccessStrategy::Index { storage, value: physical_plan::IndexSearch::Tuple(key) });
        }
        if !parallel && spec.lock.is_none() && source.sampling.is_none() && source.snapshot.is_none() {
            if let Some((storage, value)) = super::scan::prepared::parameter_prefix(
                catalog, &input.handle, source, input.origin.primary_key, &spec.filter,
            )? {
                return Ok(AccessStrategy::Index { storage, value });
            }
        }
    }
    let allowed = |name: &[u8]| {
        hint.is_none_or(|h| {
            h.names
                .iter()
                .any(|candidate| name_matches(false, candidate, name))
                != h.exclude
        })
    };
    let keys = access::search_keys(&spec.filter);
    // A narrow, analyzed scan that fits on one page can test its
    // residuals without a second index-to-heap lookup.
    if hint.is_none() && catalog.seqscan_enabled() && !parallel && spec.order.is_empty()
        && spec.filter.len() > 1 && keys.len() < spec.filter.len()
        && match catalog.analyzed_rows(source)? {
            Some(rows) => scan_cost::heap_pages(f64::from(rows), catalog.estimated_payload(source)?) <= 1.0,
            None => false,
        }
    {
        return Ok(AccessStrategy::Base(PrimaryKeySelection::Full));
    }
    if hint.is_none() && !catalog.index_scans_enabled() {
        return Ok(if parallel {
            AccessStrategy::ParallelScan
        } else {
            AccessStrategy::Base(PrimaryKeySelection::Full)
        });
    }
    let policy = match hint {
        None => IndexPolicy::Automatic,
        Some(h) if h.force => IndexPolicy::ForceIndex,
        _ if allowed(b"PRIMARY") => IndexPolicy::AllowPrimary,
        _ => IndexPolicy::ExcludePrimary,
    };
    use crate::access::ScanPath;
    let path = crate::access::read_access(&keys, input.origin.primary_key, policy, || {
        catalog.index(&input.handle, allowed, |id, use_range| {
            access::index_search_key(&keys, id, use_range)
        })
    })?.ok_or(Unsupported)?;
    Ok(match path {
        ScanPath::Base(crate::access::PrimaryKeySelection::Full) if parallel => AccessStrategy::ParallelScan,
        ScanPath::Base(selection) => AccessStrategy::Base(selection),
        ScanPath::Index((storage, value)) => AccessStrategy::Index { storage, value },
    })
}
