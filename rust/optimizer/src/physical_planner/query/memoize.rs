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

//! Prove complete parameter sets before reusing lateral scan results.
use physical_plan::OperatorKind;
use super::*;
use query::{ColumnRef, Expr};

#[derive(Default)]
struct Parameter { column: Option<u64>, relation: usize }

impl Parameter {
    fn accepts(&mut self, expr: &Expr) -> bool {
        match expr {
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(var),
            } if var.relation.0 == self.relation && var.column_type.sql_type.is_signed_integer() => {
                let Some(id) = var.catalog_id() else {
                    return false;
                };
                *self.column.get_or_insert(id.0) == id.0
            }
            Expr::OuterColumn { .. } | Expr::OuterOutput { .. } | Expr::Subquery { .. } => false,
            _ => !expr.any_child(|child| !self.accepts(child)),
        }
    }

    fn visit(&mut self, plan: &LogicalPlan<'_>, in_cte: bool, catalog: &impl PlanCatalog) -> bool {
        match plan {
            LogicalPlan::Project { columns, input, .. } => {
                columns
                    .iter()
                    .all(|t| (in_cte || t.expression.is_immutable()) && self.accepts(&t.expression))
                    && self.visit(input, in_cte, catalog)
            }
            LogicalPlan::Filter { predicates, input } => {
                // An unbounded independent scan can have a huge result.
                // For a top-level scan require a parameterized restriction.
                if !predicates.iter().all(|p| {
                    (in_cte || p.is_immutable()) && !p.any_child(|expr| !self.accepts(expr))
                }) {
                    return false;
                }
                match &**input {
                    LogicalPlan::Scan { table, lock: None, .. } if self.relation == 0 && !in_cte =>
                        table.sampling.is_none() && table.snapshot.is_none()
                            && !catalog.locks_rows() && catalog.can_reorder_scan(table)
                            && predicates.iter().any(|p| p.any_child(Expr::references_outer)),
                    _ => self.visit(input, in_cte, catalog),
                }
            }
            LogicalPlan::Inline {
                lateral: false,
                input,
                ..
            } if !in_cte => {
                self.visit(input, true, catalog) && matches!(**input, LogicalPlan::Recursive { .. })
            }
            // The CTE is materialized once per parameter. Its own volatile
            // expressions run when populating it, unlike a volatile target
            // of the parent lateral subquery which runs for every left row.
            LogicalPlan::Recursive {
                anchor,
                filter,
                projection,
                ..
            } if in_cte => {
                projection.iter().all(|t| self.accepts(&t.expression))
                    && filter
                        .iter()
                        .all(|p| !p.any_child(|expr| !self.accepts(expr)))
                    && self.visit(&anchor.input, true, catalog)
            }
            LogicalPlan::Scan { table, lock: None, .. } if self.relation > 0 && !in_cte =>
                table.sampling.is_none() && table.snapshot.is_none(),
            LogicalPlan::Limit { input, .. } if !in_cte => self.visit(input, false, catalog),
            LogicalPlan::OneRow => in_cte,
            _ => false,
        }
    }
}

pub(super) fn choose<C: PlanCatalog>(
    plan: &LogicalPlan<'_>,
    table: &RelationRef<'_>,
    relation: usize,
    catalog: &C,
) -> Result<Option<u64>, C::Error> {
    let mut key = Parameter { relation, ..Default::default() };
    if !key.visit(plan, false, catalog) {
        return Ok(None);
    }
    repeated_key(key, table, catalog)
}

fn repeated_key<C: PlanCatalog>(
    key: Parameter, table: &RelationRef<'_>, catalog: &C,
) -> Result<Option<u64>, C::Error> {
    let Some(column) = key.column else { return Ok(None) };
    Ok(
        match (
            catalog.estimated_rows(table)?,
            catalog.estimated_groups(table, column)?,
        ) {
            (Some(rows), Some(groups)) if groups > 0.0 && groups < rows => Some(column),
            _ => None,
        },
    )
}

/// Include the join test in the cached result only when every dependency of
/// both the subquery and the test is determined by a single repeated key.
pub(super) struct ProjectedLookup {
    column: u64,
    output: query::OutputOrdinal,
}

impl ProjectedLookup {
    pub(super) fn choose<C: PlanCatalog>(
        mut input: &LogicalPlan<'_>,
        driver: &RelationRef<'_>,
        on: &[query::Predicate],
        catalog: &C,
    ) -> Result<Option<Self>, C::Error> {
        let [test @ query::Predicate::Compare { left, right, operator, .. }] = on else {
            return Ok(None);
        };
        if !test.is_immutable() || access::key_comparison(*operator) != Some(query::Comparison::Eq) {
            return Ok(None);
        }
        let (field, argument) = match (left, right) {
            (Expr::Column(ColumnRef::Column(v)), arg)
            | (arg, Expr::Column(ColumnRef::Column(v))) if v.relation.0 == 1 => (v, arg),
            _ => return Ok(None),
        };
        let query::ColumnIdentity::Output(output) = field.identity else { return Ok(None) };
        if !argument.try_return_type().is_some_and(|ty| {
            access::signed_key_pair(&ty, &field.column_type.sql_type)
        }) {
            return Ok(None);
        }
        let mut key = Parameter::default();
        if let LogicalPlan::Limit { input: child, .. } = input {
            input = child;
        }
        if let LogicalPlan::Order { input: child, keys } = input {
            if !keys.iter().all(|item| item.expression.is_immutable() && key.accepts(&item.expression)) {
                return Ok(None);
            }
            input = child;
        }
        if let LogicalPlan::Distinct { input: child, .. } = input {
            input = child;
        }
        let LogicalPlan::Project { input, columns, .. } = input else { return Ok(None) };
        if !columns.iter().all(|item| {
            let expr = &item.expression;
            expr.is_immutable() && !expr.contains_set_returning_call() && key.accepts(expr)
        }) {
            return Ok(None);
        }
        let source = match &**input {
            LogicalPlan::Filter { predicates, input } => {
                if !predicates.iter().all(|test| {
                    test.is_immutable() && !test.any_child(|expr| !key.accepts(expr))
                }) {
                    return Ok(None);
                }
                &**input
            }
            other => other,
        };
        let LogicalPlan::Scan { table, lock: None, .. } = source else { return Ok(None) };
        if catalog.locks_rows() || table.sampling.is_some() || table.snapshot.is_some()
            || !catalog.can_reorder_scan(table)
        {
            return Ok(None);
        }
        // Derive an expression such as (driver.k + 1) from the original
        // parameter, without evaluating it for an empty subquery.
        fn derived(expr: &Expr, column: u64) -> bool {
            match expr {
                Expr::Column(ColumnRef::Column(var)) => {
                    var.relation.0 == 0 && var.catalog_id().is_some_and(|id| id.0 == column)
                }
                Expr::SignedInteger { .. } => true,
                Expr::Call { sql: None, operands, .. } => operands.iter().all(|e| derived(e, column)),
                _ => false,
            }
        }
        if !argument.depends_on_row() || !key.column.is_some_and(|column| derived(argument, column)) {
            return Ok(None);
        }
        Ok(repeated_key(key, driver, catalog)?.map(|column| Self { column, output }))
    }

    pub(super) fn apply<T, I>(
        &self,
        node: &mut Operator<T, I>,
        slots: &[Vec<u64>],
        filters: &mut Vec<query::Predicate>,
    ) -> Option<usize> {
        use physical_plan::{InnerReuse, JoinMethod, JoinOutput};
        let [driver, result] = slots else { return None };
        let Operator { kind: OperatorKind::Join {
            inner: Inner::Query(plan),
            condition,
            method: JoinMethod::NestedLoop { probe: None },
            ..
        }, .. } = node else { return None };
        if !condition.lateral || !condition.on_probes.is_empty() || condition.parent_width != 0
            || condition.left_nulls.is_some() || condition.reuse != InnerReuse::Scan
            || condition.output != (JoinOutput::PreserveLeft { null_width: result.len() })
        {
            return None;
        }
        let [test] = condition.predicates.as_slice() else { return None };
        let slot = InputSlot(driver.iter().position(|&id| id == self.column)?);
        let predicate = lateral_join::filter(test, driver.len())?;
        // Evaluate ON above DISTINCT and LIMIT, before null extension.
        wrap_filter(&mut plan.root, vec![predicate]);
        condition.predicates = Default::default();
        condition.reuse = InnerReuse::MemoizeBinary { first: slot, second: None };
        // Only this strict equality's own key cannot be NULL on a match.
        if matches!(filters.as_slice(), [query::Predicate::NullTest {
            operand: Expr::Column(ColumnRef::Column(var)), negated: false, row_width: None,
        }] if var.relation.0 == 1 && var.identity == query::ColumnIdentity::Output(self.output)) {
            filters.clear();
            condition.output = JoinOutput::Anti;
            return Some(result.len());
        }
        None
    }
}

// Only plain integer comparisons are safe to bypass when a row fails
// the copied predicate. In particular, do not suppress a volatile ON
// call or an error produced by another qualification.
fn simple_test(p: &query::Predicate) -> bool {
    let atom = |e: &Expr| match e {
        Expr::Column(ColumnRef::Column(v)) => v.column_type.sql_type.is_signed_integer(),
        Expr::SignedInteger { .. } => true,
        _ => false,
    };
    match p {
        query::Predicate::Truth(Expr::Boolean(_)) => true,
        query::Predicate::Compare { left, right, operator, .. } =>
            atom(left) && atom(right) && access::key_comparison(*operator).is_some(),
        _ => false,
    }
}

// Cache the filtered projection, before ON is evaluated for each caller.
// Keep the original WHERE equality above the LEFT join. It rejects a
// null-extended row even when no projected row passed the copied test.
pub(super) fn filtered_projection<C: PlanCatalog>(
    input: &LogicalPlan<'_>, table: &RelationRef<'_>, on: &[query::Predicate],
    filters: &[query::Predicate], catalog: &C,
) -> Result<Option<(u64, query::Predicate)>, C::Error> {
    let LogicalPlan::Project { columns, input, .. } = input else { return Ok(None) };
    let LogicalPlan::Scan { table: base, lock: None, .. } = &**input else { return Ok(None) };
    if base.sampling.is_some() || base.snapshot.is_some()
        || !on.iter().chain(filters).all(simple_test)
    {
        return Ok(None);
    }
    let mut key = Parameter::default();
    if !columns.iter().all(|item| {
        let e = &item.expression;
        e.is_immutable() && !e.contains_window() && !e.contains_aggregate()
            && !e.contains_set_returning_call() && key.accepts(e)
    }) {
        return Ok(None);
    }
    let output = |expr: &Expr| {
        let Expr::Column(ColumnRef::Column(v)) = expr else { return None };
        let query::ColumnIdentity::Output(slot) = v.identity else { return None };
        if v.relation.0 != 1 { return None; }
        Some(&columns.get(slot.0)?.expression)
    };
    let selective = |left: &Expr, right: &Expr| {
        matches!(output(left), Some(e) if e.references_outer() && !e.depends_on_row())
            && matches!(output(right), Some(Expr::Column(ColumnRef::Column(_))))
    };
    let Some(test) = filters.iter().find(|p| matches!(p,
        query::Predicate::Compare { left, right, operator, .. }
            if access::key_comparison(*operator) == Some(query::Comparison::Eq)
                && (selective(left, right) || selective(right, left))
    )) else { return Ok(None) };
    Ok(repeated_key(key, table, catalog)?.map(|id| (id, test.clone())))
}

/// A constant append contains a bounded set of keys that repeats for every
/// row on its left. Only reuse a correlated scan when its entire result is
/// a forwarded key, optionally falling back to a local scan column.
pub(super) fn forwarded<T, I>(
    outer: &Operator<T, I>,
    inner: &physical_plan::Inner<T, I>,
    width: usize,
    previous: &[u64],
) -> Option<physical_plan::InnerReuse> {
    use physical_plan::{
        Inner, InnerReuse, Operator as Node, Projection, ProjectionItem,
    };
    let Node { kind: OperatorKind::Join {
        inner: source,
        condition,
        ..
    }, .. } = outer
    else {
        return None;
    };
    if !constant_append(source) || condition.lateral || condition.reuse != InnerReuse::Materialize {
        return None;
    }
    let Inner::Query(plan) = inner else {
        return None;
    };
    let [output] = plan.output.columns() else {
        return None;
    };
    if !output.sql_type.is_signed_integer() {
        return None;
    }
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = &plan.root
    else {
        return None;
    };
    let slot = match items.as_slice() {
        [ProjectionItem::Forward(slot)] => *slot,
        [ProjectionItem::Compute { expr, .. }] => {
            // A local fallback can vary per inner row without adding an
            // outer dependency. Check both physical slots before caching.
            let physical_expr::PhysicalExprKind::FirstNonNull { inputs, .. } = expr.kind() else {
                return None;
            };
            let [key, fallback] = inputs.as_slice() else {
                return None;
            };
            if fallback.input_slot()?.0 < width || !key.result_type().is_signed_integer() {
                return None;
            }
            key.input_slot()?
        }
        _ => return None,
    };
    let Node { kind: OperatorKind::BindOuter { input }, .. } = input.as_ref() else {
        return None;
    };
    super::shape::full_scan(input)?;
    let column = *previous.get(slot.0.checked_sub(width.checked_sub(previous.len())?)?)?;
    Some(InnerReuse::Memoize { slot, column })
}

pub(super) fn constant_append<T, I>(input: &physical_plan::Inner<T, I>) -> bool {
    use physical_plan::{Inner, Operator as Node, Projection, ProjectionItem};
    use physical_expr::PhysicalExprKind as Kind;
    let Inner::Query(plan) = input else {
        return false;
    };
    let Node { kind: OperatorKind::Append { children }, .. } = &plan.root else {
        return false;
    };
    children.iter().all(|arm| {
        let Node { kind: OperatorKind::Projection { input, expressions:Projection::Expressions{items,..} }, .. } = arm else { return false; };
        matches!(**input,Node { kind: OperatorKind::OneRow, .. }) && items.iter().all(|item|match item {
            ProjectionItem::Constant(..) => true,
            ProjectionItem::Compute{expr,..} => matches!(expr.kind(), Kind::Convert{input} if matches!(input.kind(),Kind::Constant(_))),
            _ => false,
        })
    })
}

/// A bounded projection over a plain scan can depend on its caller only
/// through the forwarded outer slots. Exclude computed expressions and
/// restricted scans, which could have other parameters or side effects.
pub(super) fn limited<T, I>(
    inner: &physical_plan::Inner<T, I>,
    width: usize,
) -> Option<physical_plan::InnerReuse> {
    let physical_plan::Inner::Query(plan) = inner else {
        return None;
    };
    let Operator { kind: OperatorKind::Limit {
        input, count: 1, ..
    }, .. } = &plan.root
    else {
        return None;
    };
    scan_key(input, plan.output.columns(), width)
}

fn scan_key<T, I>(
    node: &Operator<T, I>,
    columns: &[sql_types::ColumnDesc],
    width: usize,
) -> Option<physical_plan::InnerReuse> {
    use physical_plan::{
        InnerReuse, Operator as Node, Projection, ProjectionItem,
    };
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = node
    else {
        return None;
    };
    let Node { kind: OperatorKind::BindOuter { input }, .. } = input.as_ref() else {
        return None;
    };
    if super::shape::full_scan(input).is_none() || items.len() != columns.len()
    {
        return None;
    }
    let mut keys = [None; 2];
    for (item, column) in items.iter().zip(columns) {
        let slot = match item {
            ProjectionItem::Forward(slot) => slot,
            ProjectionItem::Constant(..) => continue,
            ProjectionItem::Compute { .. } => return None,
        };
        if slot.0 >= width || keys.contains(&Some(*slot)) {
            continue;
        }
        let ty = &column.sql_type;
        if !ty.is_signed_integer() && ty.builtin() != Some(sql_types::Oid::TEXT) {
            return None;
        }
        *keys.iter_mut().find(|key| key.is_none())? = Some(*slot);
    }
    Some(InnerReuse::MemoizeBinary {
        first: keys[0]?,
        second: keys[1],
    })
}

/// A null test on an actual projected literal still rejects the synthetic
/// row of a LEFT JOIN. Move it inside only when converting to an inner join.
/// Walk the preserved spine, never across a right or full null extension.
pub(super) fn reject_missing<T, I>(
    mut root: &mut Operator<T, I>,
    slots: &[Vec<u64>],
    enabled: bool,
) -> Option<()> {
    use physical_plan::{
        Inner, InnerReuse, JoinMethod, JoinOutput, Operator as Node, Projection, ProjectionItem,
    };
    use physical_expr::{PhysicalExpr, PhysicalExprKind as Kind};
    while let Node { kind: OperatorKind::Projection { input, .. }, .. } = root {
        root = input
    }
    let Node { kind: OperatorKind::Filter { input, predicates }, .. } = root else {
        return None;
    };
    let [test] = predicates.as_slice() else {
        return None;
    };
    let Kind::IsNotNull(field) = test.kind() else {
        return None;
    };
    if let Kind::Convert { input: record } = field.kind() {
        // Casting a missing composite to text is strict. If the lateral
        // scan only forwards a caller slot, its qualification can run
        // directly on the bound input without reconstructing the record.
        let slot = record.input_slot()?.0;
        let width = slots.iter().map(Vec::len).sum::<usize>().checked_sub(1)?;
        if field.result_type().oid() != sql_types::Oid::TEXT
            || record.result_type().record_fields().is_none()
            || slot != width
            || slots.last()?.len() != 1
        {
            return None;
        }
        let Node { kind: OperatorKind::Join {
            inner: Inner::Query(plan),
            condition,
            method: JoinMethod::NestedLoop { probe: None },
            ..
        }, .. } = input.as_mut()
        else {
            return None;
        };
        if !condition.lateral
            || condition.left_nulls.is_some()
            || condition.parent_width != 0
            || !matches!(condition.output, JoinOutput::PreserveLeft { null_width: 1 })
            || !condition.on_probes.is_empty()
            || !matches!(condition.reuse, InnerReuse::Scan)
            || !condition.predicates.iter().all(|p| {
                let expr = match p.kind() {
                    Kind::Truth(e) => e.kind(),
                    other => other,
                };
                matches!(expr,Kind::Constant(v) if v.as_i64().ok()==Some(Some(1)))
            })
        {
            return None;
        }
        let Node { kind: OperatorKind::Projection {
            input: bound,
            expressions: Projection::Expressions { items, .. },
        }, .. } = &mut plan.root
        else {
            return None;
        };
        let [ProjectionItem::Forward(source)] = items.as_slice() else {
            return None;
        };
        if source.0 >= width
            || !matches!(&**bound,Node { kind: OperatorKind::BindOuter{input}, .. } if matches!(**input,Node { kind: OperatorKind::Scan{..}, .. }))
        {
            return None;
        }
        let check = super::lateral_join::remap(test, &|i| (i == slot).then_some(source.0))?;
        super::wrap_filter(bound.as_mut(), vec![check]);
        condition.output = JoinOutput::Matches;
        condition.predicates = Default::default();
        *root = std::mem::replace(input.as_mut(), Node::draft(OperatorKind::OneRow));
        return Some(());
    }
    let slot = field.input_slot()?.0;
    let mut current = input.as_mut();
    let mut width = slots.iter().map(Vec::len).sum::<usize>();
    for fields in slots.iter().rev() {
        width -= fields.len();
        let Node { kind: OperatorKind::Join {
            outer,
            inner,
            condition,
            method,
        }, .. } = current
        else {
            return None;
        };
        if condition.left_nulls.is_some()
            || condition.parent_width != 0
            || !condition.on_probes.is_empty()
            || !matches!(
                condition.output,
                JoinOutput::PreserveLeft { .. } | JoinOutput::Matches
            )
        {
            return None;
        }
        if slot < width {
            if !matches!(inner, Inner::Table(_)) || condition.lateral {
                return None;
            }
            current = outer;
            continue;
        }
        if !condition.lateral
            || !matches!(condition.output,JoinOutput::PreserveLeft{null_width} if null_width==fields.len())
            || !matches!(method, JoinMethod::NestedLoop { probe: None })
        {
            return None;
        }
        let Inner::Query(plan) = inner else {
            return None;
        };
        let key = scan_key(&plan.root, plan.output.columns(), width)?;
        let Node { kind: OperatorKind::Projection {
            input: bound,
            expressions: Projection::Expressions { items, .. },
        }, .. } = &mut plan.root
        else {
            return None;
        };
        let ProjectionItem::Constant(value, _) = items.get(slot - width)? else {
            return None;
        };
        let marker = PhysicalExpr::constant(value.clone(), field.result_type().clone());
        let check =
            PhysicalExpr::try_new(Kind::IsNotNull(marker), test.result_type().clone()).ok()?;
        super::wrap_filter(bound.as_mut(), vec![check]);
        condition.output = JoinOutput::Matches;
        condition.reuse = if enabled { key } else { InnerReuse::Scan };
        *root = std::mem::replace(input.as_mut(), Node::draft(OperatorKind::OneRow));
        return Some(());
    }
    None
}

/// A sampled scan may carry an additional rate parameter. If the
/// equality key is already distinct, no pair of parameters can repeat.
pub(super) fn sample_repeats<C: PlanCatalog>(
    input: &LogicalPlan<'_>,
    table: &RelationRef<'_>,
    on: &[query::Predicate],
    catalog: &C,
) -> Result<bool, C::Error> {
    if !matches!(input,LogicalPlan::Project{input,..} if matches!(**input,LogicalPlan::Sample{..}))
    {
        return Ok(false);
    }
    let [query::Predicate::Compare { left, right, .. }] = on else {
        return Ok(false);
    };
    let key = [left, right].into_iter().find_map(|e| match e {
        Expr::Column(ColumnRef::Column(v)) if v.relation.0 == 0 => v.catalog_id(),
        _ => None,
    });
    let Some(column) = key else { return Ok(false) };
    Ok(
        matches!((catalog.estimated_rows(table)?,catalog.estimated_join_keys(table,column.0)?),(Some(rows),Some(n)) if n>0.0 && n<rows),
    )
}

/// Binary caching needs a complete key. Accept a single repeated signed
/// column with only constant arguments around it in an integer series.
pub(super) fn series_key<C: PlanCatalog>(
    expr: &Expr,
    table: &RelationRef<'_>,
    catalog: &C,
) -> Result<Option<u64>, C::Error> {
    use sql_types::postgres::builtins::procedure::*;
    let Expr::Call {
        function: query::Function::Procedure(p),
        operands,
        ..
    } = expr
    else {
        return Ok(None);
    };
    if !matches!(
        p.oid,
        GENERATE_SERIES
            | GENERATE_SERIES_STEP
            | GENERATE_SERIES_BIGINT
            | GENERATE_SERIES_BIGINT_STEP
    ) {
        return Ok(None);
    }
    let mut column = None;
    for arg in operands {
        match arg {
            Expr::Column(ColumnRef::Column(v))
                if v.relation.0 == 0 && v.column_type.sql_type.is_signed_integer() =>
            {
                let Some(id) = v.catalog_id() else {
                    return Ok(None);
                };
                if *column.get_or_insert(id.0) != id.0 {
                    return Ok(None);
                }
            }
            Expr::SignedInteger { .. } | Expr::Literal(_) => {}
            _ => return Ok(None),
        }
    }
    let Some(id) = column else { return Ok(None) };
    Ok(
        matches!((catalog.estimated_rows(table)?,catalog.estimated_join_keys(table,id)?),
        (Some(rows),Some(keys)) if keys>0.0 && keys<rows)
        .then_some(id),
    )
}

/// Recognize a scalar SELECT of a single outer field, without a FROM
/// clause or a predicate. Nothing else may be evaluated by the probe.
pub(super) fn scalar_field<T, I>(node: &Operator<T, I>) -> Option<InputSlot> {
    use physical_plan::{Operator as Node, ProbeKind, Projection, ProjectionItem as Item};
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = node
    else {
        return None;
    };
    if !matches!(items.as_slice(), [Item::Forward(_)]) {
        return None;
    }
    let Node { kind: OperatorKind::ScalarApply { outer, probes }, .. } = &**input else {
        return None;
    };
    if super::shape::full_scan(outer).is_none()
        && !matches!(&**outer,Node { kind: OperatorKind::BindOuter{input}, .. } if matches!(**input,Node { kind: OperatorKind::OneRow, .. }))
    {
        return None;
    }
    let [probe] = probes.as_slice() else {
        return None;
    };
    // fixed_for_scan marks a grandparent parameter independent only
    // for this invocation of the enclosing LATERAL input.
    if (probe.fixed_for_scan() && !matches!(**outer, Node { kind: OperatorKind::BindOuter { .. }, .. }))
        || !matches!(probe.kind, ProbeKind::Scalar(_))
    {
        return None;
    }
    let Node { kind: OperatorKind::Projection { input, expressions }, .. } = &probe.input else {
        return None;
    };
    if !matches!(&**input,Node { kind: OperatorKind::BindOuter{input}, .. } if matches!(**input,Node { kind: OperatorKind::OneRow, .. })) {
        return None;
    }
    match expressions {
        Projection::Prefix(1) => Some(InputSlot(0)),
        Projection::Expressions { items, .. } => match items.as_slice() {
            [Item::Forward(slot)] => Some(*slot),
            _ => None,
        },
        _ => None,
    }
}

/// A nullable projection is evaluated before entering the lateral
/// input. Cache by its value (including the null-extended case), only
/// when every branch forwards exactly that parameter over plain scans.
pub(super) fn forwarded_group<T, I>(
    root: &mut Operator<T, I>,
    slots: &[Vec<u64>],
) -> Option<()> {
    use physical_plan::{
        Inner, InnerReuse, JoinMethod, JoinOutput, Operator as Node, Projection,
        ProjectionItem as Item,
    };
    let [driver, projected, lateral] = slots else {
        return None;
    };
    if projected.len() != 1 || lateral.len() != 1 {
        return None;
    }
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(plan),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    }, .. } = root
    else {
        return None;
    };
    let Node { kind: OperatorKind::Join {
        condition: first, ..
    }, .. } = &**outer
    else {
        return None;
    };
    if !matches!(first.output, JoinOutput::PreserveLeft { null_width: 1 })
        || first.left_nulls.is_some()
        || first.lateral
        || !condition.lateral
        || condition.reuse != InnerReuse::Scan
        || !condition.on_probes.is_empty()
        || !matches!(plan.output.columns(),[col] if col.sql_type.is_signed_integer())
    {
        return None;
    }
    let key = InputSlot(driver.len());
    let accepts = |n: &Node<T, I>| {
        if let Some(slot) = scalar_field(n) {
            return slot == key
                && matches!(n,Node { kind: OperatorKind::Projection{
                input,expressions:Projection::Expressions{items,..}
            }, .. } if matches!(items.as_slice(),[Item::Forward(out)] if out.0==key.0+1)
                && matches!(&**input, Node { kind: OperatorKind::ScalarApply{outer,..}, .. } if matches!(**outer,Node { kind: OperatorKind::BindOuter{..}, .. })));
        }
        let Node { kind: OperatorKind::Projection {
            input,
            expressions: Projection::Expressions { items, .. },
        }, .. } = n
        else {
            return false;
        };
        if !matches!(items.as_slice(),[Item::Forward(slot)] if *slot==key) {
            return false;
        }
        let Node { kind: OperatorKind::BindOuter { input }, .. } = &**input else {
            return false;
        };
        if super::shape::full_scan(input).is_some() {
            return true;
        }
        matches!(&**input,Node { kind: OperatorKind::Join{outer,inner:Inner::Table(_),condition:c,method:JoinMethod::NestedLoop{probe:None}}, .. }
        if super::shape::full_scan(outer).is_some() && !c.lateral && c.on_probes.is_empty()
        && c.output == JoinOutput::Matches && c.left_nulls.is_none()
        && c.predicates.iter().all(|p| {
            use physical_expr::PhysicalExprKind as Kind;
            let inner = match p.kind() { Kind::Truth(inner) => inner, _ => p };
            matches!(inner.kind(), Kind::Constant(v) if v.as_i64().ok() == Some(Some(1)))
        }))
    };
    let safe = match &plan.root {
        Node { kind: OperatorKind::Append { children }, .. } => !children.is_empty() && children.iter().all(accepts),
        n => accepts(n),
    };
    if safe {
        if let Node { kind: OperatorKind::Projection { input, .. }, .. } = &mut plan.root {
            if let Node { kind: OperatorKind::BindOuter { input }, .. } = &mut **input {
                if let Node { kind: OperatorKind::Join { condition, .. }, .. } = &mut **input {
                    condition.predicates = Default::default();
                    condition.reuse = InnerReuse::Materialize;
                }
            }
        }
        condition.reuse = InnerReuse::MemoizeBinary {
            first: key,
            second: None,
        };
    }
    Some(())
}

/// Match a built-in numeric comparison of scan columns, optionally
/// converted from text. Keep the unconverted inputs as the binary key.
fn numeric_parameter(test: &query::Predicate) -> Option<u64> {
    use sql_types::Oid;
    let query::Predicate::Compare {
        left,
        right,
        operator: query::ComparisonOperator::Catalog(proc),
        ..
    } = test
    else {
        return None;
    };
    if proc.oid != sql_types::postgres::builtins::procedure::NUMERIC_EQ || !test.is_immutable() {
        return None;
    }
    let input = |expr: &Expr| {
        let (expr, expected) = match expr {
            Expr::Call {
                function: query::Function::Cast,
                operands,
                return_type,
                sql: None,
                ..
            } if return_type.is_dynamic_numeric() && operands.len() == 1 => {
                (&operands[0], Oid::TEXT)
            }
            _ => (expr, Oid::NUMERIC),
        };
        let Expr::Column(ColumnRef::Column(var)) = expr else {
            return None;
        };
        (var.column_type.sql_type.builtin() == Some(expected))
            .then_some((var.relation.0, var.catalog_id()?.0))
    };
    match (input(left)?, input(right)?) {
        ((0, key), (1, _)) | ((1, _), (0, key)) => Some(key),
        _ => None,
    }
}

pub(super) fn numeric_pair<C: PlanCatalog>(
    driver: &RelationRef<'_>,
    inner: &RelationRef<'_>,
    on: &[query::Predicate],
    catalog: &C,
) -> Result<Option<[u64; 2]>, C::Error> {
    use crate::physical_planner::cost::{CPU_OPERATOR_COST, CPU_TUPLE_COST};
    let [first, second] = on else { return Ok(None) };
    let (Some(a), Some(b)) = (numeric_parameter(first), numeric_parameter(second)) else {
        return Ok(None);
    };
    if a == b
        || catalog.locks_rows()
        || [driver, inner].iter().any(|table| {
            table.sampling.is_some()
                || table.snapshot.is_some()
                || table.index_hints.is_some()
                || !catalog.can_reorder_scan(table)
        })
        || catalog.strict_join_columns(driver, &[a, b])?
    {
        return Ok(None);
    }
    let (Some(rows), Some(scanned), Some(first), Some(second)) = (
        catalog.analyzed_rows(driver)?,
        catalog.analyzed_rows(inner)?,
        catalog.estimated_groups(driver, a)?,
        catalog.estimated_groups(driver, b)?,
    ) else {
        return Ok(None);
    };
    if first < 1. || second < 1. || first.max(second) >= rows || scanned < 1. {
        return Ok(None);
    }
    // Estimate occupied pairs under independent uniform draws. Neither
    // marginal alone proves that a pair repeats. Charge both key hashes
    // against the saved scans and guard the full fanout against work_mem.
    let pairs = f64::from(first) * f64::from(second);
    let probes = f64::from(rows);
    let misses = (pairs * (1. - (1. - 1. / pairs).powf(probes))).max(f64::from(first.max(second)));
    if (probes - misses) * f64::from(scanned) * CPU_TUPLE_COST <= probes * 2. * CPU_OPERATOR_COST {
        return Ok(None);
    }
    let (Some(width), Some(budget)) = (catalog.scan_width(inner), catalog.work_mem_bytes()) else {
        return Ok(None);
    };
    Ok(scan_cost::fits_buffer(
        rows * scanned,
        catalog.estimated_payload(inner)?,
        width,
        budget,
    )
    .then_some([a, b]))
}

/// Only replace an unparameterized full rescan. Keep the original ON
/// group intact, after BindOuter, so empty scans and short-circuiting
/// still suppress the same cast errors. Cache only complete inner rows.
pub(super) fn cache_pair<C: PlanCatalog>(
    root: &mut Operator<C::Table, C::Index>,
    slots: &[Vec<u64>],
    columns: &[catalog_types::Column],
    keys: [u64; 2],
    catalog: &C,
) -> Result<(), C::Error> {
    use physical_plan::{
        InnerReuse, JoinMethod, JoinOutput, PhysicalPlan, Projection, ProjectionItem,
    };
    let Operator { kind: OperatorKind::Join {
        outer,
        inner,
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    }, .. } = root
    else {
        return Ok(());
    };
    let Inner::Table(table) = inner else {
        return Ok(());
    };
    if condition.reuse != InnerReuse::Scan
        || !condition.on_probes.is_empty()
        || condition.lateral
        || condition.parent_width != 0
        || condition.output != JoinOutput::Matches
        || condition.left_nulls.is_some()
        || super::shape::full_scan(outer).is_none()
        || !catalog.can_prefilter_scan(table)?
    {
        return Ok(());
    }
    let [driver, scan] = slots else { return Ok(()) };
    let [Some(first), Some(second)] =
        keys.map(|id| driver.iter().position(|&field| field == id).map(InputSlot))
    else {
        return Ok(());
    };
    let Some(output) = scan
        .iter()
        .map(|id| {
            columns
                .iter()
                .find(|c| c.id == *id)
                .map(|c| c.column_type.clone())
        })
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(());
    };
    let source = std::mem::replace(
        inner,
        Inner::Query(Box::new(PhysicalPlan {
            root: Operator::draft(OperatorKind::OneRow),
            output: sql_types::RowLayout::new(output),
        })),
    );
    let Inner::Query(plan) = inner else {
        unreachable!()
    };
    let bound = Operator::draft(OperatorKind::BindOuter {
        input: Box::new(super::outer_node(source)),
    });
    let filter = Operator::draft(OperatorKind::Filter {
        input: Box::new(bound),
        predicates: std::mem::take(&mut condition.predicates),
    });
    let items = (driver.len()..driver.len() + scan.len())
        .map(|i| ProjectionItem::Forward(InputSlot(i)))
        .collect();
    plan.root = Operator::draft(OperatorKind::Projection {
        input: Box::new(filter),
        expressions: Projection::from_items(items, 0),
    });
    condition.lateral = true;
    condition.reuse = InnerReuse::MemoizeBinary {
        first,
        second: Some(second),
    };
    Ok(())
}
