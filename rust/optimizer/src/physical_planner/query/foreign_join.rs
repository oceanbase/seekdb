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

//! Cost an equijoin with a constant key and a further lookup on a
//! remaining member of the key. A validated foreign key changes the
//! estimate, never which predicates must be enforced.
use physical_plan::OperatorKind;
use super::{access, lateral_join, LogicalPlan, PlanCatalog, ProjectionSpec};
use physical_plan::{
    Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator as Node, PhysicalPlan,
    PrimaryKeySelection, PrimaryScan, ScanAccess,
};
use query::{ColumnRef, Comparison, Expr, JoinKind, Predicate, RelationRef};
use physical_expr::InputSlot;
use sql_types::{ColumnDesc, Oid, RowLayout};

struct Join<'a, 's> {
    tables: [&'a RelationRef<'s>; 3],
    pairs: Vec<(u64, u64)>,
    fixed: usize,
    lookup: (u64, u64),
}

pub(super) struct Path {
    keys: Vec<(u64, u64)>,
    fixed: (u64, u64),
    lookup: Option<(u64, u64)>,
    pub(super) columns: Vec<ColumnDesc>,
}

fn pair(p: &Predicate, relation: usize) -> Option<(u64, u64)> {
    let (v, id) = access::join_equality(p, query::RelationIndex(relation))?;
    if v.relation.0 != 0 || v.column_type.sql_type.builtin() != Some(Oid::INT4) {
        return None;
    }
    Some((v.catalog_id()?.0, id))
}

fn inputs<'a, 's>(node: &'a LogicalPlan<'s>, spec: &ProjectionSpec<'_>) -> Option<Join<'a, 's>> {
    let [Predicate::Compare {
        left: Expr::Column(ColumnRef::Column(v)),
        operator,
        right: Expr::SignedInteger { .. },
        ..
    }] = spec.filter.as_slice()
    else {
        return None;
    };
    if v.relation.0 != 0
        || access::key_comparison(*operator) != Some(Comparison::Eq)
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || !spec.having.is_empty()
        || !spec.order.is_empty()
        || spec.distinct
        || !spec
            .projection
            .iter()
            .all(|p| matches!(p.expression, Expr::Column(_)))
    {
        return None;
    }
    let LogicalPlan::Join {
        left,
        right,
        conditions,
        on_probes,
        kind: JoinKind::Inner,
        lock: None,
    } = node
    else {
        return None;
    };
    let [p] = conditions.as_slice() else {
        return None;
    };
    if !on_probes.is_empty() {
        return None;
    }
    let (x, z) = pair(p, 2)?;
    let LogicalPlan::Join {
        left: a,
        right: b,
        conditions,
        on_probes,
        kind: JoinKind::Inner,
        lock: None,
    } = &**left
    else {
        return None;
    };
    if conditions.len() < 2 || !on_probes.is_empty() {
        return None;
    }
    let (
        LogicalPlan::Scan {
            table: a,
            lock: None,
            ..
        },
        LogicalPlan::Scan {
            table: b,
            lock: None,
            ..
        },
        LogicalPlan::Scan {
            table: c,
            lock: None,
            ..
        },
    ) = (&**a, &**b, &**right)
    else {
        return None;
    };
    let tables = [a, b, c];
    if tables
        .iter()
        .any(|t| t.index_hints.is_some() || t.sampling.is_some())
    {
        return None;
    }
    let pairs = conditions
        .iter()
        .map(|p| pair(p, 1))
        .collect::<Option<Vec<_>>>()?;
    let id = v.catalog_id()?.0;
    let fixed = pairs.iter().position(|(k, _)| *k == id)?;
    if x == id {
        return None;
    }
    let y = pairs.iter().find(|(k, _)| *k == x)?.1;
    Some(Join {
        tables,
        pairs,
        fixed,
        lookup: (y, z),
    })
}

pub(super) fn estimate<C: PlanCatalog>(
    catalog: &C,
    node: &LogicalPlan<'_>,
    spec: &ProjectionSpec<'_>,
) -> Result<Option<Path>, C::Error> {
    let Some(Join {
        tables: [a, b, c],
        mut pairs,
        fixed,
        lookup,
    }) = inputs(node, spec)
    else {
        return Ok(None);
    };
    let (Some(na), Some(nb), Some(nc)) = (
        catalog.estimated_rows(a)?,
        catalog.estimated_rows(b)?,
        catalog.estimated_rows(c)?,
    ) else {
        return Ok(None);
    };
    let mapping = pairs.iter().map(|&(x, y)| (y, x)).collect::<Vec<_>>();
    let referenced = catalog.foreign_join(b, a, &mapping)?;
    let fixed = pairs.remove(fixed);
    let (Some(dx), Some(dy)) = (
        catalog.estimated_join_keys(a, fixed.0)?,
        catalog.estimated_join_keys(b, fixed.1)?,
    ) else {
        return Ok(None);
    };
    let left = (na / dx.max(1.)).max(1.);
    let right = (nb / dy.max(1.)).max(1.);
    // The fixed equality already filters both scans. Count its selectivity
    // only once for a foreign key, and skip it among the residual keys.
    let mut rows = right;
    if !referenced {
        rows *= left;
        for &(x, y) in &pairs {
            let (Some(da), Some(db)) = (
                catalog.estimated_join_keys(a, x)?,
                catalog.estimated_join_keys(b, y)?,
            ) else {
                return Ok(None);
            };
            rows /= da.max(db).max(1.);
        }
    }
    // Compare random probes into the third table with a sequential pass.
    // On a large intermediate result build both restricted hash tables.
    let probe_cost = catalog.random_page_cost() * f64::from(nc.max(2.).log2());
    if f64::from(right) * probe_cost < f64::from(left) {
        return Ok(None);
    }
    let hash = f64::from(rows.max(1.)) * probe_cost > f64::from(nc);
    Ok(Some(Path {
        keys: pairs,
        fixed,
        lookup: hash.then_some(lookup),
        columns: vec![],
    }))
}

fn hash<T, I>(
    left: Node<T, I>,
    right: Inner<T, I>,
    keys: Vec<(InputSlot, InputSlot)>,
    widths: (usize, usize),
) -> Node<T, I> {
    Node::draft(OperatorKind::Join {
        outer: Box::new(left),
        inner: right,
        method: JoinMethod::HashPairs {
            keys,
            widths,
            build_left: true,
        },
        condition: JoinCondition {
            reuse: InnerReuse::Scan,
            lateral: false,
            parent_width: 0,
            on_probes: vec![],
            predicates: Default::default(),
            output: JoinOutput::Matches,
            left_nulls: None,
        },
    })
}

impl Path {
    pub(super) fn apply<T, I>(mut self, root: &mut Node<T, I>, slots: &[Vec<u64>]) -> Option<()> {
        let [a, b, c] = slots else { return None };
        let slot = |s: &[u64], x| s.iter().position(|&id| id == x).map(InputSlot);
        let Node { kind: OperatorKind::IndexNestedLoopJoin(last), .. } = root else {
            return None;
        };
        let Node { kind: OperatorKind::IndexNestedLoopJoin(first), .. } = &*last.outer else {
            return None;
        };
        if first.suffix.is_some()
            || last.suffix.is_some()
            || self.columns.len() != a.len() + b.len() + c.len()
        {
            return None;
        }
        let Node { kind: OperatorKind::Filter { predicates, .. }, .. } = &*first.outer else {
            return None;
        };
        let [test] = predicates.as_slice() else {
            return None;
        };
        let (x, y) = (slot(a, self.fixed.0)?, slot(b, self.fixed.1)?);
        let bound = lateral_join::remap(test, &|i| (i == x.0).then_some(y.0))?;
        let keys = self
            .keys
            .iter()
            .map(|&(x, y)| Some((slot(a, x)?, slot(b, y)?)))
            .collect::<Option<Vec<_>>>()?;
        let lookup = match self.lookup {
            Some((y, z)) => Some((slot(b, y)?, slot(c, z)?)),
            None => None,
        };
        let Node { kind: OperatorKind::IndexNestedLoopJoin(first), .. } = std::mem::replace(&mut *last.outer, Node::draft(OperatorKind::OneRow))
        else {
            unreachable!()
        };
        let scan = |table| Node::draft(OperatorKind::Scan {
            table,
            access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
        });
        let child = Node::draft(OperatorKind::Filter {
            input: Box::new(scan(first.inner.table)),
            predicates: physical_expr::ExpressionGroup::predicates(vec![bound]),
        });
        let parent = *first.outer;
        let mut columns = self.columns.split_off(a.len());
        let plan = |root, columns| {
            Inner::Query(Box::new(PhysicalPlan {
                root,
                output: RowLayout::new(columns),
            }))
        };
        if let Some(key) = lookup {
            let Node { kind: OperatorKind::IndexNestedLoopJoin(last), .. } = std::mem::replace(root, Node::draft(OperatorKind::OneRow)) else {
                unreachable!()
            };
            let right = hash(
                child,
                Inner::Table(last.inner.table),
                vec![key],
                (b.len(), c.len()),
            );
            *root = hash(
                parent,
                plan(right, columns),
                keys,
                (a.len(), b.len() + c.len()),
            );
        } else {
            columns.truncate(b.len());
            *last.outer = hash(parent, plan(child, columns), keys, (a.len(), b.len()));
        }
        Some(())
    }
}
