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

//! Column coverage, output layout and ordering guarantees for scans.
use crate::plan::AccessStrategy;
use super::ProjectionSpec;
use crate::{ScanTable, Unsupported};
use crate::access::{IndexSearch, PrimaryKeySelection};
use query::{ColumnRef, Comparison, Expr, Predicate};

fn has_equality(filter: &[Predicate]) -> bool {
    filter.iter().any(|p| {
        matches!(
            p,
            Predicate::Compare {
                operator, ..
            } if crate::access::key_comparison(*operator) == Some(Comparison::Eq)
        )
    })
}

impl ProjectionSpec<'_> {
    /// Projecting an entire non-null key preserves row identity. A nullable
    /// UNIQUE column may contain many NULLs. Keep DISTINCT across expressions
    /// and hidden ORDER BY items, whose validation still depends on it.
    pub(super) fn remove_redundant_distinct<C: crate::PlanCatalog>(
        &mut self,
        input: &ScanTable<C::Table>,
        catalog: &mut C,
    ) -> Result<(), C::Error> {
        if !self.distinct
            || !input.ordinary
            || !self.group_keys.is_empty()
            || !self.having.is_empty()
            || !self
                .projection
                .iter()
                .all(|t| matches!(t.expression, Expr::Column(ColumnRef::Column(_))))
            || self
                .order
                .iter()
                .any(|k| crate::key_output(&self.projection, &k.expression).is_none())
        {
            return Ok(());
        }
        let Some(primary) = input.origin.primary_key else {
            return Ok(());
        };
        let projects = |id| {
            self.projection.iter().any(|t| {
                matches!(&t.expression, Expr::Column(ColumnRef::Column(v))
                if v.catalog_id().is_some_and(|c| c.0 == id)
                    && v.column_type.sql_type.is_signed_integer())
            })
        };
        let mut unique = projects(primary);
        if !unique {
            catalog.visit_indexes(&input.handle, |_, meta| {
                unique |= meta.unique_non_null && projects(meta.column.id);
            })?;
        }
        self.distinct = !unique;
        Ok(())
    }

    /// Rules supply keys. Only the planner has the projection, residuals and
    /// ordering needed to choose the output layout before pricing a candidate.
    pub(super) fn index_search(
        &self,
        primary: u64,
        column: &crate::access::IndexColumn,
        key: IndexSearch,
    ) -> Option<IndexSearch> {
        use IndexSearch::*;
        match key {
            Tuple(_) => None, // Tuple bounds require a separate catalog binding.
            SignedRange { .. } => column.signed.then_some(key),
            CoveringPoint { column: id, .. } if id != column.id => None,
            Point(value) | CoveringPoint { value, .. } => {
                Some(if column.signed && self.covered_by(primary, column.id) {
                    CoveringPoint { column: column.id, value }
                } else {
                    Point(value)
                })
            }
        }
    }

    // Signed index entries contain exactly these two values. Keep every
    // residual predicate and let lowering map column IDs to the compact row.
    fn covered_by(&self, primary: u64, key: u64) -> bool {
        let covered = |expr: &Expr| match expr {
            Expr::SignedInteger { .. } => true,
            Expr::Column(ColumnRef::Column(v)) => {
                v.column_type.sql_type.is_signed_integer()
                    && v.catalog_id().is_some_and(|id| id.0 == primary || id.0 == key)
            }
            _ => false,
        };
        primary != key
            && !self.distinct
            && self.group_keys.is_empty()
            && self.having.is_empty()
            && self.projection.iter().all(|t| covered(&t.expression))
            && self
                .order
                .iter()
                .all(|k| matches!(k.expression, Expr::OutputRef { .. }) || covered(&k.expression))
            && self.filter.iter().all(|p| match p {
                Predicate::Compare { left, right, .. } => covered(left) && covered(right),
                Predicate::Between {
                    subject,
                    lower,
                    upper,
                    ..
                } => covered(subject) && covered(lower) && covered(upper),
                _ => false,
            })
    }
}

/// Requirements of one query block. A streaming scan may stop at OFFSET + LIMIT
/// only if the projected rows preserve scan order and all filters are accounted for.
pub(super) struct ScanGoal {
    primary_asc: bool,
    streaming: bool,
    limit: crate::RowLimit,
}

impl ScanGoal {
    pub fn new(
        spec: &ProjectionSpec<'_>,
        primary: Option<u64>,
        limit: crate::RowLimit,
    ) -> Self {
        let streaming = !spec.order.is_empty()
            && !spec.distinct
            && spec.group_keys.is_empty()
            && spec.having.is_empty()
            && !spec
                .projection
                .iter()
                .any(|t| t.expression.contains_aggregate() || t.expression.contains_window());
        let primary_asc = match spec.order.as_slice() {
            [key] if !key.descending => {
                let expression = match &key.expression {
                    Expr::OutputRef { index, .. } => spec.projection.get(index.0).map(|t| &t.expression),
                    expr => Some(expr),
                };
                matches!(expression, Some(Expr::Column(ColumnRef::Column(v)))
                    if v.catalog_id().is_some_and(|id| Some(id.0) == primary))
            }
            _ => false,
        };
        Self {
            primary_asc,
            streaming,
            limit,
        }
    }

    pub fn skips_sort<I>(&self, access: &AccessStrategy<I>, unique: bool) -> bool {
        self.streaming
            && match access {
                AccessStrategy::Base(PrimaryKeySelection::Point(_)) => true,
                AccessStrategy::Index {
                    value: IndexSearch::Point(_) | IndexSearch::CoveringPoint { .. },
                    ..
                } if unique => true,
                AccessStrategy::Index {
                    value: IndexSearch::CoveringPoint { .. },
                    ..
                } => self.primary_asc,
                _ => false,
            }
    }

    /// Compare candidates against the same estimated output size. For equality
    /// filters use the same sqrt(n) heuristic as the default access model.
    pub fn sort_rows(&self, rows: f64, width: Option<u64>, filter: &[Predicate]) -> Option<f64> {
        if !self.streaming {
            return None;
        }
        let hits = if has_equality(filter) { rows.sqrt() } else { rows };
        Some(width.map_or(hits, |w| hits.min(w as f64)))
    }

    pub fn row_goal(&self, exact_ordered_point: bool) -> Option<u64> {
        if !exact_ordered_point {
            return None;
        }
        self.limit.count.map(|n| n.saturating_add(self.limit.offset))
    }
}

impl<I> AccessStrategy<I> {
    /// Bind only the winning scan's compact row layout.
    pub(super) fn apply_layout<T>(&self, input: &mut ScanTable<T>) -> Result<(), Unsupported> {
        match self {
            Self::Index {
                value: IndexSearch::CoveringPoint { column, .. },
                ..
            } => {
                let primary = input.origin.primary_key.ok_or(Unsupported)?;
                input.slots.clear();
                input.slots.extend([primary, *column]);
            }
            Self::Fulltext { output, .. } => {
                input.slots.clear();
                input.slots.push(*output);
            }
            _ => {}
        }
        Ok(())
    }
}
