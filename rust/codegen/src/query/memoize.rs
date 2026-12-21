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
use super::*;
use query::{ColumnRef, Expr};

#[derive(Default)]
struct Parameter(Option<u64>);

impl Parameter {
    fn accepts(&mut self, expr: &Expr) -> bool {
        match expr {
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(var),
            } if var.relation.0 == 0 && var.column_type.sql_type.is_signed_integer() => {
                let Some(id) = var.catalog_id() else {
                    return false;
                };
                *self.0.get_or_insert(id.0) == id.0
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
                    && self.visit(anchor, true)
            }
            LogicalPlan::OneRow => in_cte,
            _ => false,
        }
    }
}

pub(super) fn choose<C: PlanCatalog>(
    plan: &LogicalPlan<'_>,
    table: &RelationRef<'_>,
    catalog: &C,
) -> Result<Option<u64>, C::Error> {
    let mut key = Parameter::default();
    if !key.visit(plan, false) {
        return Ok(None);
    }
    let Some(column) = key.0 else { return Ok(None) };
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

/// A constant append contains a bounded set of keys that repeats for every
/// row on its left. Only reuse a correlated scan when its entire result is
/// a forwarded key, optionally falling back to a local scan column.
pub(super) fn forwarded<T, I>(
    outer: &PhysicalNode<T, I>,
    inner: &executor::plan::Inner<T, I>,
    width: usize,
    previous: &[u64],
) -> Option<executor::plan::InnerReuse> {
    use executor::plan::{
        Inner, InnerReuse, PhysicalNode as Node, PrimaryKeySelection, PrimaryScan, Projection,
        ProjectionItem, ScanAccess,
    };
    let Node::Join {
        inner: source,
        condition,
        ..
    } = outer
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
    let Node::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    } = &plan.root
    else {
        return None;
    };
    let slot = match items.as_slice() {
        [ProjectionItem::Forward(slot)] => *slot,
        [ProjectionItem::Compute { expr, .. }] => {
            // A local fallback can vary per inner row without adding an
            // outer dependency. Check both physical slots before caching.
            let scalar::PhysicalExprKind::FirstNonNull { inputs, .. } = expr.kind() else {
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
    let Node::BindOuter { input } = input.as_ref() else {
        return None;
    };
    if !matches!(
        &**input,
        Node::Scan {
            access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
            ..
        }
    ) {
        return None;
    }
    let column = *previous.get(slot.0.checked_sub(width.checked_sub(previous.len())?)?)?;
    Some(InnerReuse::Memoize { slot, column })
}

pub(super) fn constant_append<T, I>(input: &executor::plan::Inner<T, I>) -> bool {
    use executor::plan::{Inner, PhysicalNode as Node, Projection, ProjectionItem};
    use scalar::PhysicalExprKind as Kind;
    let Inner::Query(plan) = input else {
        return false;
    };
    let Node::Append { children } = &plan.root else {
        return false;
    };
    children.iter().all(|arm| {
        let Node::Projection { input, expressions:Projection::Expressions{items,..} } = arm else { return false; };
        matches!(**input,Node::OneRow) && items.iter().all(|item|match item {
            ProjectionItem::Constant(_) => true,
            ProjectionItem::Compute{expr,..} => matches!(expr.kind(), Kind::Convert{input} if matches!(input.kind(),Kind::Constant(_))),
            _ => false,
        })
    })
}

/// A bounded projection over a plain scan can depend on its caller only
/// through the forwarded outer slots. Exclude computed expressions and
/// restricted scans, which could have other parameters or side effects.
pub(super) fn limited<T, I>(
    inner: &executor::plan::Inner<T, I>,
    width: usize,
) -> Option<executor::plan::InnerReuse> {
    let executor::plan::Inner::Query(plan) = inner else {
        return None;
    };
    let PhysicalNode::Limit {
        input, count: 1, ..
    } = &plan.root
    else {
        return None;
    };
    scan_key(input, plan.output.columns(), width)
}

fn scan_key<T, I>(
    node: &PhysicalNode<T, I>,
    columns: &[sql_types::ColumnDesc],
    width: usize,
) -> Option<executor::plan::InnerReuse> {
    use executor::plan::{
        InnerReuse, PhysicalNode as Node, PrimaryKeySelection, PrimaryScan, Projection,
        ProjectionItem, ScanAccess,
    };
    let Node::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    } = node
    else {
        return None;
    };
    let Node::BindOuter { input } = input.as_ref() else {
        return None;
    };
    if !matches!(
        &**input,
        Node::Scan {
            access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
            ..
        }
    ) || items.len() != columns.len()
    {
        return None;
    }
    let mut keys = [None; 2];
    for (item, column) in items.iter().zip(columns) {
        let slot = match item {
            ProjectionItem::Forward(slot) => slot,
            ProjectionItem::Constant(_) => continue,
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
    mut root: &mut PhysicalNode<T, I>,
    slots: &[Vec<u64>],
    enabled: bool,
) -> Option<()> {
    use executor::plan::{
        Inner, InnerReuse, JoinMethod, JoinOutput, PhysicalNode as Node, Projection, ProjectionItem,
    };
    use scalar::{PhysicalExpr, PhysicalExprKind as Kind};
    while let Node::Projection { input, .. } = root {
        root = input
    }
    let Node::Filter { input, predicates } = root else {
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
        let Node::Join {
            inner: Inner::Query(plan),
            condition,
            method: JoinMethod::NestedLoop { probe: None },
            ..
        } = input.as_mut()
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
        let Node::Projection {
            input: bound,
            expressions: Projection::Expressions { items, .. },
        } = &mut plan.root
        else {
            return None;
        };
        let [ProjectionItem::Forward(source)] = items.as_slice() else {
            return None;
        };
        if source.0 >= width
            || !matches!(&**bound,Node::BindOuter{input} if matches!(**input,Node::Scan{..}))
        {
            return None;
        }
        let check = super::lateral_join::remap(test, &|i| (i == slot).then_some(source.0))?;
        **bound = Node::Filter {
            input: Box::new(std::mem::replace(bound.as_mut(), Node::OneRow)),
            predicates: vec![check],
        };
        condition.output = JoinOutput::Matches;
        condition.predicates.clear();
        *root = std::mem::replace(input.as_mut(), Node::OneRow);
        return Some(());
    }
    let slot = field.input_slot()?.0;
    let mut current = input.as_mut();
    let mut width = slots.iter().map(Vec::len).sum::<usize>();
    for fields in slots.iter().rev() {
        width -= fields.len();
        let Node::Join {
            outer,
            inner,
            condition,
            method,
        } = current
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
        let Node::Projection {
            input: bound,
            expressions: Projection::Expressions { items, .. },
        } = &mut plan.root
        else {
            return None;
        };
        let ProjectionItem::Constant(value) = items.get(slot - width)? else {
            return None;
        };
        let marker = PhysicalExpr::constant(value.clone(), field.result_type().clone());
        let check =
            PhysicalExpr::try_new(Kind::IsNotNull(marker), test.result_type().clone()).ok()?;
        **bound = Node::Filter {
            input: Box::new(std::mem::replace(bound.as_mut(), Node::OneRow)),
            predicates: vec![check],
        };
        condition.output = JoinOutput::Matches;
        condition.reuse = if enabled { key } else { InnerReuse::Scan };
        *root = std::mem::replace(input.as_mut(), Node::OneRow);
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
