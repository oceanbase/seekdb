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

    fn visit(&mut self, plan: &LogicalPlan<'_>, in_cte: bool) -> bool {
        match plan {
            LogicalPlan::Project { columns, input, .. } => {
                columns
                    .iter()
                    .all(|t| (in_cte || t.expression.is_immutable()) && self.accepts(&t.expression))
                    && self.visit(input, in_cte)
            }
            LogicalPlan::Filter { predicates, input } => {
                predicates.iter().all(|p| {
                    (in_cte || p.is_immutable()) && !p.any_child(|expr| !self.accepts(expr))
                }) && self.visit(input, in_cte)
            }
            LogicalPlan::Inline {
                lateral: false,
                input,
                ..
            } if !in_cte => {
                self.visit(input, true) && matches!(**input, LogicalPlan::Recursive { .. })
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
                    && self.visit(&anchor.input, true)
            }
            LogicalPlan::Scan { table, lock: None, .. } if self.relation > 0 && !in_cte =>
                table.sampling.is_none() && table.snapshot.is_none(),
            LogicalPlan::Limit { input, .. } if self.relation > 0 && !in_cte => self.visit(input,false),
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
    if !key.visit(plan, false) {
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
