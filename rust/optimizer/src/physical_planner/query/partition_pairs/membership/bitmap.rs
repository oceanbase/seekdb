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

//! Parameterized bitmap probes for a correlated anti join. The partition
//! equality limits the search to one leaf, but still needs a row-level check.
use physical_plan::OperatorKind;
use super::*;
use physical_expr::PhysicalExprKind as Kind;

fn outer_key(expr: &PhysicalExpr, width: usize) -> bool {
    match expr.kind() {
        Kind::Input(slot) => slot.0 < width,
        Kind::Constant(_) => true,
        Kind::Call {
            function,
            arguments,
            ..
        } => {
            sql_types::postgres::builtins::OPERATORS
                .iter()
                .any(|op| op.procedure.oid == function.oid())
                && arguments.iter().all(|arg| outer_key(arg, width))
        }
        _ => false,
    }
}

fn probe(expr: &PhysicalExpr, width: usize) -> Option<(usize, &Arc<PhysicalExpr>)> {
    let (a, b) = match expr.kind() {
        Kind::Call {
            function,
            arguments,
            ..
        } if function.comparison() == Some(query::Comparison::Eq) => {
            let [a, b] = arguments.as_ref() else {
                return None;
            };
            (a, b)
        }
        Kind::NativeCompare(query::Comparison::Eq, _, a, b) => (a, b),
        _ => return None,
    };
    if !a.result_type().is_signed_integer() || a.result_type() != b.result_type() {
        return None;
    }
    let (column, key) = if outer_key(a, width) {
        (b, a)
    } else if outer_key(b, width) {
        (a, b)
    } else {
        return None;
    };
    Some((column.input_slot()?.0.checked_sub(width)?, key))
}

pub(super) fn build<C: PlanCatalog>(
    catalog: &C,
    tables: [&C::Table; 2],
    slots: &[u64],
    inner: &Input<C::Table, C::Index>,
    conditions: &[Predicate],
    test: &crate::SubqueryTest,
    filters: &[Predicate],
) -> Result<Option<Node<C::Table, C::Index>>, C::Error> {
    let mut bindings = PhysicalExprBuilder::join(vec![slots]);
    let (mut quals, _) = bindings.subquery(&inner.slots, conditions, test)?;
    let mut pairs = vec![];
    for (i, qual) in quals.iter().enumerate() {
        let Some((r, key)) = probe(qual, slots.len()) else {
            continue;
        };
        let Some(l) = key.input_slot() else { continue };
        let id = slots[l.0];
        let bounds = match access::index_search_key(&access::search_keys(filters), id, true) {
            Some(physical_plan::IndexSearch::SignedRange { lower, upper }) => lower..=upper,
            _ => i64::MIN..=i64::MAX,
        };
        pairs = catalog.aligned_partitions(tables, [id, inner.slots[r]], bounds)?;
        if !pairs.is_empty() {
            let route = quals.remove(i);
            quals.insert(0, route);
            break;
        }
    }
    if pairs.is_empty() {
        return Ok(None);
    }
    let (intersection, terms) = match &quals[1..] {
        [q] => match q.kind() {
            Kind::Or(args) => (false, &args[..]),
            Kind::And(args) => (true, &args[..]),
            _ => return Ok(None),
        },
        args => (true, args),
    };
    if terms.len() < 2 {
        return Ok(None);
    }
    let Some(keys) = terms
        .iter()
        .map(|e| probe(e, slots.len()))
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    let mut columns = vec![];
    inner.append_columns(&mut columns)?;
    let output = RowLayout::new(columns);
    let tests = filters
        .iter()
        .map(|p| bindings.predicate(p))
        .collect::<Result<Vec<_>, _>>()?;
    let mut children = vec![];
    for [(left, _), (right, _)] in pairs {
        let mut paths = vec![];
        for &(slot, key) in &keys {
            let Some(index) = catalog.bitmap_key(&right, inner.slots[slot], false)? else {
                return Ok(None);
            };
            paths.push((index, key.clone()));
        }
        children.push(Node::draft(OperatorKind::Join {
            outer: Box::new(filtered(left, &tests)),
            inner: Inner::Query(Box::new(PhysicalPlan {
                root: Node::draft(OperatorKind::Scan {
                    table: right,
                    access: ScanAccess::BitmapProbes {
                        intersection,
                        paths,
                    },
                }),
                output: output.clone(),
            })),
            method: JoinMethod::NestedLoop { probe: None },
            condition: JoinCondition {
                output: JoinOutput::Anti,
                left_nulls: None,
                predicates: physical_expr::ExpressionGroup::predicates(quals.clone()),
                lateral: true,
                parent_width: 0,
                on_probes: vec![],
                reuse: InnerReuse::Scan,
            },
        }));
    }
    Ok(Some(Node::draft(OperatorKind::Append { children })))
}
