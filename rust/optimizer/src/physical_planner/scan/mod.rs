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

//! Choose a scan and its output layout from the query block's requirements.

mod fulltext;
mod index;
mod properties;

pub(super) use fulltext::match_predicate;
pub use index::{equality, range, IndexRule};

use self::fulltext::fulltext_search;
use self::properties::ScanGoal;
use super::{best::Best, cost::ScanEstimate, Planner, ProjectionSpec};
use crate::access::{read_primary, IndexSearch, PrimaryKeyOperand, PrimaryKeySelection, Rank};
use crate::plan::{AccessStrategy, Source};
use crate::{Optimizer, PlanCatalog, ScanTable, Unsupported};
use catalog_types::name_matches;
use query::{
    ColumnRef, Expr, FulltextMatch, Predicate, RelationIndex, RelationRef, TableIndexHints,
};

/// Decide before consuming a binding. When this stage cannot model the
/// supplied hints, a base read is legal only for advisory clauses.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum IndexPolicy {
    Search,
    FullScan,
}

impl IndexPolicy {
    pub(super) fn for_unmodeled_hints(hint: Option<&TableIndexHints<'_>>) -> Result<Self, Unsupported> {
        match hint {
            None => Ok(Self::Search),
            Some(h) if h.force => Err(Unsupported),
            Some(_) => Ok(Self::FullScan),
        }
    }
}

impl<C: PlanCatalog> Planner<'_, C> {
    pub(super) fn plan_scan<'sql>(
        &mut self,
        spec: &mut ProjectionSpec<'sql>,
        relation: RelationIndex,
        source: &RelationRef<'_>,
        limit: crate::RowLimit,
        parallel: bool,
    ) -> Result<Source<'sql, C::Table, C::Index>, C::Error> {
        let hint = source.index_hints.as_ref();
        let policy = IndexPolicy::for_unmodeled_hints(hint.filter(|h| h.multiple))?;
        let mut input = self.catalog.take_table(source)?;
        spec.remove_redundant_distinct(&input, self.catalog)?;
        let access = if let Some((column, search)) = match_predicate(&spec.filter) {
            if hint.is_some() || spec.distinct || !input.fulltext {
                return Err(Unsupported.into());
            }
            let matched = FulltextMatch {
                column,
                search: search.into(),
            };
            let access = fulltext_search(
                matched,
                &spec.projection,
                relation,
                self.catalog.fulltext(&input.handle)?,
            )?;
            spec.filter.clear();
            access
        } else {
            if !input.ordinary {
                return Err(Unsupported.into());
            }
            self.catalog.require_base(&input.handle)?;
            let (access, ordered) = match policy {
                IndexPolicy::FullScan => (AccessStrategy::Base(PrimaryKeySelection::Full), false),
                IndexPolicy::Search => {
                    let goal = ScanGoal::new(spec, input.origin.primary_key, limit);
                    self.ordinary_scan(spec, &input, hint, &goal)?
                }
            };
            spec.skip_sort = ordered;
            match access {
                AccessStrategy::Base(PrimaryKeySelection::Full) if parallel => {
                    AccessStrategy::ParallelScan
                }
                other => other,
            }
        };
        access.apply_layout(&mut input)?;
        Ok(Source::Scan {
            table: input.handle,
            origin: input.origin,
            slots: input.slots,
            access,
        })
    }

    /// Candidate evaluation borrows the requirements. Only the winner can remove a sort.
    fn ordinary_scan(
        &mut self,
        spec: &ProjectionSpec<'_>,
        input: &ScanTable<C::Table>,
        hint: Option<&TableIndexHints<'_>>,
        goal: &ScanGoal,
    ) -> Result<(AccessStrategy<C::Index>, bool), C::Error> {
        if hint.is_none() && !spec.filter.is_empty() {
            if let Some((storage, key)) = self.catalog.tuple_index(&input.handle, &spec.filter)? {
                let access = AccessStrategy::Index {
                    storage,
                    value: IndexSearch::Tuple(key),
                };
                return Ok((access, false));
            }
        }
        let primary = input.origin.primary_key;
        let mut base = read_primary(&spec.filter, primary);
        let candidate = match hint {
            Some(_) => Some((Rank::FullScan, None)),
            None => primary.and_then(|id| competing_scan(&base, &spec.filter, id)),
        };
        if let (Some(primary), Some((rank, width))) = (primary, candidate) {
            if width == Some(0) {
                return Ok((AccessStrategy::Base(base), false));
            }
            let rows = if hint.is_none() {
                self.catalog
                    .scan_rows(&input.handle)?
                    .filter(|n| n.is_finite() && *n >= 0.)
            } else {
                None
            };
            let mut paths = ScanPaths {
                optimizer: self.optimizer,
                spec,
                goal,
                primary,
                rows,
                sort_rows: rows.and_then(|n| goal.sort_rows(n, width, &spec.filter)),
                best: Best::new(),
            };
            if hint.is_none() {
                paths.offer_base(base, rank, width);
            }
            self.catalog.visit_indexes(&input.handle, |storage, meta| {
                if allowed(hint, meta.name) {
                    paths.offer_index(storage, meta);
                }
            })?;
            if let Some(winner) = paths.best.finish() {
                return Ok(winner);
            }
        }
        if hint.is_some_and(|h| h.force) {
            return Err(Unsupported.into());
        }
        if !allowed(hint, b"PRIMARY") {
            base = PrimaryKeySelection::Full;
        }
        let access = AccessStrategy::Base(base);
        let ordered = goal.skips_sort(&access, false);
        Ok((access, ordered))
    }
}

fn allowed(hint: Option<&TableIndexHints<'_>>, name: &[u8]) -> bool {
    hint.is_none_or(|h| {
        h.names
            .iter()
            .any(|candidate| name_matches(false, candidate, name))
            != h.exclude
    })
}

/// A streaming competition for one table. Missing statistics use rank and ID.
struct ScanPaths<'a, 'sql, I> {
    optimizer: &'a Optimizer,
    spec: &'a ProjectionSpec<'sql>,
    goal: &'a ScanGoal,
    primary: u64,
    rows: Option<f64>,
    sort_rows: Option<f64>,
    best: Best<(AccessStrategy<I>, bool), Rank>,
}

impl<I> ScanPaths<'_, '_, I> {
    fn offer_base(&mut self, base: PrimaryKeySelection, rank: Rank, width: Option<u64>) {
        let score = self.rows.map_or(0., |rows| {
            (self.optimizer.scan_cost)(ScanEstimate {
                rank,
                rows,
                width,
                column: None,
                covering: false,
                sort_rows: self.sort_rows,
                row_goal: None,
            })
        });
        self.best
            .offer(score, rank, 0, (AccessStrategy::Base(base), false));
    }

    fn offer_index(&mut self, storage: I, meta: crate::catalog::IndexMeta<'_>) {
        let column = &meta.column;
        let Some((rank, value)) = self.optimizer.index_rules.iter().find_map(|rule| {
            let (rank, key) = rule(&self.spec.filter, column)?;
            Some((rank, self.spec.index_search(self.primary, column, key)?))
        }) else {
            return;
        };
        let covering = matches!(value, IndexSearch::CoveringPoint { .. });
        let access = AccessStrategy::Index { storage, value };
        let ordered = self.goal.skips_sort(&access, column.unique);
        let score = self.rows.map_or(0., |rows| {
            (self.optimizer.scan_cost)(ScanEstimate {
                sort_rows: if ordered { None } else { self.sort_rows },
                row_goal: self.goal.row_goal(
                    ordered
                        && self.spec.filter.len() == 1
                        && matches!(rank, Rank::Equality | Rank::UniqueEquality),
                ),
                rank,
                rows,
                width: None,
                column: Some(column),
                covering,
            })
        });
        self.best.offer(score, rank, meta.id, (access, ordered));
    }
}

/// A primary-only range needs no secondary metadata. Leave the choice of
/// operators on other columns to the registered rules, including range rules.
fn references_other_column(expr: &Expr, primary: u64) -> bool {
    match expr {
        Expr::Column(ColumnRef::Column(var)) => var.catalog_id().is_none_or(|id| id.0 != primary),
        _ => expr.any_child(|child| references_other_column(child, primary)),
    }
}

fn competing_scan(
    base: &PrimaryKeySelection,
    filter: &[Predicate],
    primary: u64,
) -> Option<(Rank, Option<u64>)> {
    use PrimaryKeyOperand::Signed;
    match base {
        PrimaryKeySelection::Point(_) => None,
        PrimaryKeySelection::Full => (!filter.is_empty()).then_some((Rank::FullScan, None)),
        PrimaryKeySelection::Range { lower, upper } => {
            if !filter
                .iter()
                .any(|p| p.any_child(|e| references_other_column(e, primary)))
            {
                return None;
            }
            let (Signed(lo), Signed(hi)) = (lower, upper) else {
                return Some((Rank::BoundedPrimary, None));
            };
            let rank = if *lo == i64::MIN || *hi == i64::MAX {
                Rank::OpenPrimary
            } else {
                Rank::BoundedPrimary
            };
            let width = if lo > hi {
                0
            } else {
                hi.abs_diff(*lo).saturating_add(1)
            };
            Some((rank, Some(width)))
        }
    }
}
