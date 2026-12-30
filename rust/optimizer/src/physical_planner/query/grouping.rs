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

//! Prove which grouping columns are determined by retained keys.
use physical_plan::OperatorKind;
use super::{LogicalPlan, PlanCatalog, ProjectionSpec};
use query::{ColumnRef, Comparison, Expr, JoinKind, Predicate, Var};

fn column(e: &Expr) -> Option<&Var> {
    match e {
        Expr::Column(ColumnRef::Column(var)) => Some(var),
        _ => None,
    }
}

pub(super) fn reduce<C: PlanCatalog>(
    node: &LogicalPlan<'_>,
    catalog: &C,
    spec: &mut ProjectionSpec<'_>,
) -> Result<(), C::Error> {
    let vars = spec
        .group_keys
        .iter()
        .map(|k| match &k.expression {
            Expr::OutputRef { index, .. } => column(&spec.projection.get(index.0)?.expression),
            e => column(e),
        })
        .collect::<Option<Vec<_>>>();
    let Some(vars) = vars else { return Ok(()) };
    let mut drop = Vec::new();
    let mut visit = |scan: &LogicalPlan<'_>| -> Result<(), C::Error> {
        let LogicalPlan::Scan {
            relation, table, ..
        } = scan
        else {
            return Ok(());
        };
        let fields = vars
            .iter()
            .enumerate()
            .filter_map(|(pos, var)| {
                if var.relation != *relation {
                    return None;
                }
                Some((pos, var.catalog_id()?.0))
            })
            .collect::<Vec<_>>();
        if fields.len() > 1 {
            let ids = fields.iter().map(|(_, id)| *id).collect::<Vec<_>>();
            if let Some(key) = catalog.grouping_key(table, &ids)? {
                drop.extend(
                    fields
                        .iter()
                        .filter(|(_, id)| !key.contains(id))
                        .map(|(pos, _)| *pos),
                );
            }
        }
        Ok(())
    };
    match node {
        LogicalPlan::Scan { .. } => visit(node)?,
        LogicalPlan::Join {
            left,
            right,
            kind,
            conditions,
            ..
        } => {
            // A NULL-extended row need not have a matching base row.
            if !matches!(kind, JoinKind::Right | JoinKind::Full) {
                visit(left)?;
            }
            if !matches!(kind, JoinKind::Left | JoinKind::Full) {
                visit(right)?;
            }
            if matches!(kind, JoinKind::Inner | JoinKind::Straight) {
                for cond in conditions {
                    let Predicate::Compare {
                        operator,
                        left,
                        right,
                        ..
                    } = cond
                    else {
                        continue;
                    };
                    if super::access::key_comparison(*operator) != Some(Comparison::Eq) {
                        continue;
                    }
                    let (Some(a), Some(b)) = (column(left), column(right)) else {
                        continue;
                    };
                    if a.column_type.sql_type != b.column_type.sql_type {
                        continue;
                    }
                    let (Some(i), Some(j)) = (
                        vars.iter().position(|v| *v == a),
                        vars.iter().position(|v| *v == b),
                    ) else {
                        continue;
                    };
                    if i != j && !drop.contains(&i) && !drop.contains(&j) {
                        drop.push(i.max(j));
                    }
                }
            }
        }
        _ => return Ok(()),
    }
    if drop.len() < vars.len() {
        spec.hash_group = catalog.hash_aggregation_enabled();
        spec.dependent_keys = drop;
    }
    Ok(())
}

/// A record image operator can distinguish two representations of the
/// same logical group. Only logical equality to a constant fixes its key.
pub(super) fn restrict<C: PlanCatalog>(
    catalog: &C,
    spec: &mut ProjectionSpec<'_>,
) -> Result<(), C::Error> {
    let [key] = spec.group_keys.as_slice() else {
        return Ok(());
    };
    if !spec.group_sets.is_empty() || !spec.group_parameters.is_empty() || !spec.order.is_empty() {
        return Ok(());
    }
    let expr = match &key.expression {
        Expr::OutputRef { index, .. } => &spec.projection[index.0].expression,
        e => e,
    };
    let Some(var) = column(expr) else {
        return Ok(());
    };
    let ty = &var.column_type.sql_type;
    if !ty.is_composite() {
        return Ok(());
    }
    if matches!(spec.having.as_slice(), [filter] if filter.fixes_record_key(expr)) {
        spec.filter.append(&mut spec.having);
        spec.fixed_group = true;
        return Ok(());
    }
    if catalog.hash_aggregation_enabled()
        && spec.can_hash_group_inputs()
        && catalog.hashable_record(ty.oid())?
    {
        spec.hash_group = true;
        spec.hash_record = true;
    }
    Ok(())
}

/// Return simple keys for which a change of comparison order preserves
/// both the partition and the semantics of each projected expression.
fn simple_keys(spec: &ProjectionSpec<'_>) -> Option<Vec<Expr>> {
    if spec.group_keys.len() < 2
        || spec.lock.is_some()
        || !spec.group_sets.is_empty()
        || spec.distinct
        || !spec.having.is_empty()
        || !spec.group_parameters.is_empty()
        || spec
            .projection
            .iter()
            .any(|t| t.expression.contains_window())
    {
        return None;
    }
    spec.group_keys
        .iter()
        .map(|k| {
            let e = match &k.expression {
                Expr::OutputRef { index, .. } => &spec.projection.get(index.0)?.expression,
                e => e,
            };
            column(e).map(|_| e.clone())
        })
        .collect()
}

/// An inner merge emits equal values on both sides. Retain the first
/// syntactic representative of a group, even if it is on the right.
pub(super) fn merge_order(spec: &mut ProjectionSpec<'_>, pairs: Vec<(Expr, Expr)>) {
    let Some(groups) = simple_keys(spec) else {
        return;
    };
    for (lhs, rhs) in pairs {
        let mut matching = groups
            .iter()
            .enumerate()
            .filter(|(_, g)| **g == lhs || **g == rhs);
        let Some((_, key)) = matching.next() else {
            break;
        };
        spec.group_path.push(key.clone());
        spec.dependent_keys.extend(matching.map(|(i, _)| i));
    }
}

pub(super) fn derived_path(node: &LogicalPlan<'_>, spec: &mut ProjectionSpec<'_>) {
    let LogicalPlan::Inline {
        input,
        lateral: false,
        ..
    } = node
    else {
        return;
    };
    let LogicalPlan::Order { input, keys } = input.as_ref() else {
        return;
    };
    let LogicalPlan::Project { columns, .. } = input.as_ref() else {
        return;
    };
    let Some(groups) = simple_keys(spec) else {
        return;
    };
    for key in keys {
        if key.descending || key.nulls_first || key.comparison != Default::default() {
            break;
        }
        let Some(slot) = crate::key_output(columns, &key.expression) else {
            break;
        };
        let Some(group) = groups.iter().find(|e| {
            column(e).is_some_and(|var| match var.identity {
                query::ColumnIdentity::Output(index) => index.0 == slot,
                _ => var.catalog_id().is_some_and(|id| id.0 == slot as u64 + 1),
            })
        }) else {
            break;
        };
        spec.group_path.push(group.clone());
    }
}

pub(super) fn indexed_path<C: PlanCatalog>(
    table: &C::Table,
    source: &query::RelationRef<'_>,
    catalog: &C,
    spec: &mut ProjectionSpec<'_>,
) -> Result<Option<super::AccessStrategy<C::Index>>, C::Error> {
    let Some(mut expressions) = simple_keys(spec) else {
        return Ok(None);
    };
    let count = expressions.len();
    let mut required = std::collections::BTreeSet::new();
    for item in &spec.projection {
        item.expression.read_columns(&mut required);
        if let Expr::Aggregate(agg) = &item.expression {
            if agg.distinct {
                for arg in &agg.arguments {
                    if column(arg).is_some() && !expressions.contains(arg) {
                        expressions.push(arg.clone());
                    }
                }
            }
        }
    }
    for key in &spec.order {
        key.expression.read_columns(&mut required);
    }
    let restriction = match spec.filter.as_slice() {
        [] => None,
        [Predicate::Compare {
            left,
            operator,
            right: Expr::SignedInteger { value, .. },
            ..
        }] if super::access::key_comparison(*operator) == Some(Comparison::Lt)
            && column(left).is_some_and(|v| v.column_type.sql_type.is_signed_integer()) =>
        {
            Some((left, *value))
        }
        _ => return Ok(None),
    };
    let Some(ids) = expressions
        .iter()
        .map(|e| Some(column(e)?.catalog_id()?.0))
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    required.extend(ids.iter().copied());
    let required = required.into_iter().collect::<Vec<_>>();
    let Some(path) = catalog.distinct_index(table, &ids, &required)? else {
        return Ok(None);
    };
    if path.positions.first().is_none_or(|&i| i >= count) {
        return Ok(None);
    }
    let mut key = physical_plan::TupleSearch {
        heap: path
            .fetch_heap
            .then_some(physical_plan::HeapFetch::Ordered),
        bound: Vec::new(),
        comparison: Comparison::Eq,
        bitmap: false,
    };
    if let Some((expr, value)) = restriction {
        // A multi-component path uses the tuple encoding, in which the
        // first component alone is a valid exclusive upper bound.
        if path.positions.len() < 2 || expressions[path.positions[0]] != *expr {
            return Ok(None);
        }
        key.bound.push(values::ScalarValue::bigint(value));
        key.comparison = Comparison::Lt;
        spec.filter.clear();
    }
    spec.group_path = path
        .positions
        .iter()
        .map(|&i| expressions[i].clone())
        .collect();
    // Approximate the setup cost of incremental sorting. If the entire
    // stream fits PostgreSQL's minimum full-sort batch, a partial ordering
    // alone doesn't justify reordering the groups and tracking run ends.
    if path.positions.iter().take_while(|&&p| p < count).count() < count
        && catalog
            .estimated_rows(source)?
            .is_some_and(|rows| rows <= 32.0)
    {
        spec.group_path.clear();
    }
    // A leading ORDER BY on plain group columns determines the order
    // of the group comparisons. Perform the sort once, below aggregation.
    if !spec.order.is_empty() && spec.dependent_keys.is_empty() {
        let requested = spec
            .order
            .iter()
            .map(|key| {
                if key.descending || key.nulls_first || key.comparison != Default::default() {
                    return None;
                }
                let e = match &key.expression {
                    Expr::OutputRef { index, .. } => &spec.projection.get(index.0)?.expression,
                    e => e,
                };
                expressions[..count].iter().position(|x| x == e)
            })
            .collect::<Option<Vec<_>>>();
        if let Some(requested) = requested {
            let groups = super::builder::group_sequence(count, requested.into_iter());
            let common = groups
                .iter()
                .zip(&path.positions)
                .take_while(|(a, b)| a == b)
                .count();
            if common < count {
                spec.group_path.truncate(common);
            }
            spec.group_sequence = groups;
            spec.order.clear();
            spec.requested_order = 0;
        }
    }
    Ok(Some(super::AccessStrategy::Index {
        storage: path.storage,
        value: physical_plan::IndexSearch::Tuple(key),
    }))
}

pub(super) fn scan_width<C: PlanCatalog>(node: &LogicalPlan<'_>, catalog: &C) -> Option<usize> {
    let LogicalPlan::Inline { input, .. } = node else {
        return None;
    };
    let LogicalPlan::Project { input, .. } = &**input else {
        return None;
    };
    let LogicalPlan::Scan { table, .. } = &**input else {
        return None;
    };
    catalog.scan_width(table)
}

/// For a single expected pass, forward the scan directly to the loop.
/// Lifting a derived key across null extension is valid only if it yields
/// NULL on an all-null input. COALESCE of bare columns has this property.
pub(super) fn lift_optional<T, I>(
    root: &mut physical_plan::Operator<T, I>,
    width: usize,
    right: usize,
) -> Option<()> {
    use physical_plan::{
        Inner, InnerReuse, JoinMethod, JoinOutput, Operator as Node, Projection,
        ProjectionItem as Item,
    };
    use physical_expr::{InputSlot, PhysicalExprKind as Kind};
    let Node { kind: OperatorKind::Join {
        inner,
        condition: c,
        method: JoinMethod::NestedLoop { probe: None },
        ..
    }, .. } = root
    else {
        return None;
    };
    if c.lateral
        || c.left_nulls.is_some()
        || c.parent_width != 0
        || !matches!(c.output, JoinOutput::PreserveLeft { .. })
        || !c.on_probes.is_empty()
    {
        return None;
    }
    let Inner::Query(plan) = inner else {
        return None;
    };
    let Node { kind: OperatorKind::Projection {
        input,
        expressions:
            Projection::Expressions {
                items,
                memo_slots: 0,
                ..
            },
    }, .. } = &mut plan.root
    else {
        return None;
    };
    super::shape::full_scan(input)?;
    let mut output = (0..width)
        .map(|i| Item::Forward(InputSlot(i)))
        .collect::<Vec<_>>();
    for item in items {
        output.push(match item {
            Item::Forward(slot) if slot.0<right=>Item::Forward(InputSlot(width+slot.0)),
            Item::Compute{expr,result_type} if matches!(expr.kind(),Kind::FirstNonNull{inputs,..} if inputs.iter().all(|e|e.input_slot().is_some())) => Item::Compute{
                expr:super::lateral_join::remap(expr,&|i| (i<right).then_some(width+i))?,
                result_type:result_type.clone(),
            },
            _=>return None,
        });
    }
    let Node { kind: OperatorKind::Scan { table, .. }, .. } = std::mem::replace(&mut **input, Node::draft(OperatorKind::OneRow)) else {
        unreachable!()
    };
    *inner = Inner::Table(table);
    c.predicates = Default::default();
    c.reuse = InnerReuse::Scan;
    c.output = JoinOutput::PreserveLeft { null_width: right };
    *root = Node::draft(OperatorKind::Projection {
        input: Box::new(std::mem::replace(root, Node::draft(OperatorKind::OneRow))),
        expressions: Projection::from_items(output, 0),
    });
    Some(())
}
