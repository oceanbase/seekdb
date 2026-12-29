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

//! Extract necessary per-input restrictions from a disjunctive join.
//! The full join condition is still checked on every candidate pair.
use super::Requirements;
use crate::{LogicalOperator, ScanBinding, Statistics, access};
use query::{ColumnRef, Comparison, Expr, JoinKind, LogicalOperator as Op, Predicate};
use sql_types::Oid;
use values::ScalarValue;

#[derive(Clone)]
pub struct BitmapKey {
    pub index: Oid,
    pub comparison: Comparison,
    pub bound: Vec<ScalarValue>,
}

struct Term {
    column: u64,
    comparison: Comparison,
    value: i64,
    expr: Expr,
}

fn extract(p: &Predicate, side: usize) -> Option<Vec<Term>> {
    match p {
        Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(v)),
            right: Expr::SignedInteger { value, .. },
            operator,
            ..
        } if v.relation.0 < 2 && v.column_type.sql_type.oid() == sql_types::Oid::INT4 => {
            let comparison = access::key_comparison(*operator)?;
            if !matches!(
                comparison,
                Comparison::Eq | Comparison::Lt | Comparison::Le | Comparison::Gt | Comparison::Ge
            ) {
                return None;
            }
            Some(if v.relation.0 == side {
                vec![Term {
                    column: v.catalog_id()?.0,
                    comparison,
                    value: *value,
                    expr: Expr::Predicate(Box::new(p.clone())),
                }]
            } else {
                vec![]
            })
        }
        Predicate::Logical { operator, operands } if matches!(operator, Op::Or | Op::And) => {
            let mut result = vec![];
            let mut unrestricted = false;
            for operand in operands {
                let Expr::Predicate(child) = operand else {
                    return None;
                };
                let terms = extract(child, side)?;
                if *operator == Op::Or && terms.is_empty() {
                    unrestricted = true
                }
                if *operator == Op::And && !result.is_empty() && !terms.is_empty() {
                    // Two local conjuncts cannot be flattened into a single OR.
                    return None;
                }
                result.extend(terms);
            }
            Some(if unrestricted { vec![] } else { result })
        }
        _ => None,
    }
}

#[derive(Clone)]
pub struct Disjunction {
    pub condition: Predicate,
    pub restrictions: [Vec<Expr>; 2],
    pub scans: [Vec<BitmapKey>; 2],
    pub reverse: bool,
}

impl Disjunction {
    pub(super) fn choose<C: Statistics>(
        catalog: &mut C,
        node: &LogicalOperator<'_>,
        spec: &Requirements<'_>,
    ) -> Result<Option<Self>, C::Error> {
        let LogicalOperator::Join {
            left,
            right,
            kind: JoinKind::Inner,
            conditions,
            on_probes,
            lock: None,
            ..
        } = node
        else {
            return Ok(None);
        };
        if !on_probes.is_empty() || !catalog.join_methods().nested_loop {
            return Ok(None);
        }
        let p = match (conditions.as_slice(), spec.filter) {
            ([p], []) | ([], [p]) => p,
            _ => return Ok(None),
        };
        if !matches!(
            p,
            Predicate::Logical {
                operator: Op::Or,
                ..
            }
        ) || !p.is_immutable()
        {
            return Ok(None);
        }
        let (Some(a), Some(b)) = (extract(p, 0), extract(p, 1)) else {
            return Ok(None);
        };
        if a.len() < 2 && b.len() < 2 {
            return Ok(None);
        }
        let mut costs = [0.0; 2];
        let mut scans = [vec![], vec![]];
        for (i, (child, terms)) in [(left, &a), (right, &b)].into_iter().enumerate() {
            let LogicalOperator::Scan {
                table, lock: None, ..
            } = child.as_ref()
            else {
                return Ok(None);
            };
            if table.sampling.is_some() || table.index_hints.is_some() {
                return Ok(None);
            };
            let rows = catalog.estimated_rows(table)?.unwrap_or(1000.0);
            let mut fraction = if terms.is_empty() { 1.0 } else { 0.0f32 };
            for term in terms {
                fraction += if term.comparison == Comparison::Eq {
                    1.0 / catalog
                        .estimated_groups(table, term.column)?
                        .unwrap_or(200.0)
                        .max(1.0)
                } else {
                    1.0 / 3.0
                };
            }
            costs[i] = rows * fraction.min(1.0);
            if terms.len() >= 2 {
                catalog.prepare_access(table, &[])?;
                scans[i] = bitmap(catalog, table, terms)?;
            }
        }
        Ok(Some(Self {
            condition: p.clone(),
            scans,
            restrictions: [a, b].map(|terms| terms.into_iter().map(|term| term.expr).collect()),
            reverse: costs[0] <= costs[1],
        }))
    }
}
/// Expand a scan disjunction into independent index probes. Bitmap union
/// deduplicates overlapping row IDs. Keep the original OR for recheck.
pub(in crate::physical_planner) fn scan<C: Statistics>(
    catalog: &C,
    source: &ScanBinding<'_>,
    filters: &[Predicate],
) -> Result<Option<Vec<BitmapKey>>, C::Error> {
    let [
        test @ Predicate::Logical {
            operator: Op::Or,
            operands,
        },
    ] = filters
    else {
        return Ok(None);
    };
    if !(2..=16).contains(&operands.len()) || !test.is_immutable()
        || !operands.iter().all(|e| matches!(e, Expr::Predicate(p)
            if matches!(**p, Predicate::Compare { comparison_type: query::ComparisonType::Value, .. }))) {
        return Ok(None);
    }
    let Some(terms) = extract(test, 0) else {
        return Ok(None);
    };
    if terms.len() != operands.len()
        || terms.iter().all(|t| t.column == terms[0].column)
        || terms
            .iter()
            .any(|t| t.comparison != Comparison::Eq || i32::try_from(t.value).is_err())
    {
        return Ok(None);
    }
    let Some(rows) = catalog.analyzed_rows(source)? else {
        return Ok(None);
    };
    if !crate::physical_planner::cost::prefer_bitmap_points(
        rows,
        catalog.estimated_payload(source)?,
        terms.len(),
    ) {
        return Ok(None);
    }
    for term in &terms {
        if !catalog.strict_join_key(source, term.column)? {
            return Ok(None);
        }
    }
    let keys = bitmap(catalog, source, &terms)?;
    Ok((!keys.is_empty()).then_some(keys))
}

fn bitmap<C: Statistics>(
    catalog: &C,
    table: &ScanBinding<'_>,
    terms: &[Term],
) -> Result<Vec<BitmapKey>, C::Error> {
    let mut groups: Vec<(u64, Comparison, Vec<ScalarValue>)> = vec![];
    for term in terms {
        let value = ScalarValue::bigint(term.value);
        if term.comparison == Comparison::Eq {
            if let Some((_, _, bound)) = groups
                .iter_mut()
                .find(|(c, op, _)| *c == term.column && *op == Comparison::Eq)
            {
                bound.push(value);
                continue;
            }
        }
        groups.push((term.column, term.comparison, vec![value]));
    }
    if groups.len() < 2 {
        return Ok(vec![]);
    }
    let mut paths = Vec::with_capacity(groups.len());
    for (column, comparison, bound) in groups {
        let Some(index) = catalog.bitmap_path(table, column, comparison != Comparison::Eq)? else {
            return Ok(vec![]);
        };
        paths.push(BitmapKey {
            index,
            comparison,
            bound,
        });
    }
    Ok(paths)
}
