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

pub mod access;
mod fulltext;
mod index;
mod properties;

pub(super) use fulltext::match_predicate;
pub use index::{equality, range, IndexRule};

use self::access::{read_primary, IndexSearch, PrimaryKeyOperand, PrimaryKeySelection, Rank};
use self::fulltext::fulltext_search;
use self::properties::ScanGoal;
use super::{best::Best, cost::ScanEstimate};
use crate::catalog::FulltextIndex;
use crate::plan::{ProjectionSpec, Source};
use crate::{Optimizer, PlanCatalog, ScanTable, Unsupported};
use catalog_types::name_matches;
use query::{ColumnRef, Expr, FulltextMatch, Predicate, RelationIndex, RelationRef};

pub enum AccessStrategy<I> {
    Base(PrimaryKeySelection),
    Index {
        storage: I,
        value: IndexSearch,
    },
    ParallelScan,
    Fulltext {
        index: FulltextIndex,
        matched: query::FulltextMatch,
        output: u64,
    },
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
            if !filter.iter().any(|p| p.any_child(|e| references_other_column(e, primary))) {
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

pub(super) fn plan_scan<'sql, C: PlanCatalog>(
    optimizer: &Optimizer,
    catalog: &mut C,
    spec: &mut ProjectionSpec<'sql>,
    relation: RelationIndex,
    source: &RelationRef<'_>,
    limit: crate::RowLimit,
    parallel: bool,
) -> Result<Source<'sql, C::Table, C::Index>, C::Error> {
    let mut input = catalog.take_table(source)?;
    spec.remove_redundant_distinct(&input, catalog)?;
    let goal = ScanGoal::new(spec, input.origin.primary_key, limit, parallel);
    let access = scan(optimizer, spec, relation, source, &input, catalog, &goal)?;
    let access = if parallel && matches!(access, AccessStrategy::Base(PrimaryKeySelection::Full)) {
        AccessStrategy::ParallelScan
    } else {
        access
    };
    access.apply_layout(&mut input)?;
    Ok(Source::Scan {
        table: input.handle,
        origin: input.origin,
        slots: input.slots,
        access,
    })
}

fn scan<C: PlanCatalog>(
    optimizer: &Optimizer,
    spec: &mut ProjectionSpec<'_>,
    relation: RelationIndex,
    source: &RelationRef<'_>,
    input: &ScanTable<C::Table>,
    catalog: &mut C,
    goal: &ScanGoal,
) -> Result<AccessStrategy<C::Index>, C::Error> {
    let hint = source.index_hints.as_ref();
    if hint.is_some_and(|h| h.multiple) {
        return Err(Unsupported.into());
    }
    let matched = match_predicate(&spec.filter);
    if matched.is_some() && (hint.is_some() || goal.parallel || spec.distinct) {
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
        let access = fulltext_search(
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
    if hint.is_none() && !spec.filter.is_empty() {
        if let Some((storage, key)) = catalog.tuple_index(&input.handle, &spec.filter)? {
            return Ok(AccessStrategy::Index {
                storage,
                value: IndexSearch::Tuple(key),
            });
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
    let primary = input.origin.primary_key;
    let mut base = read_primary(&spec.filter, primary);
    let candidate = match hint {
        Some(_) => Some((Rank::FullScan, None)),
        None => primary.and_then(|id| competing_scan(&base, &spec.filter, id)),
    };
    if let (Some(primary), Some((base_rank, width))) = (primary, candidate) {
        if width == Some(0) {
            return Ok(AccessStrategy::Base(base));
        }
        let rows = if hint.is_none() {
            catalog
                .scan_rows(&input.handle)?
                .filter(|n| n.is_finite() && *n >= 0.)
        } else {
            None
        };

        let sort_rows = rows.and_then(|n| goal.sort_rows(n, width, &spec.filter));
        let mut best = Best::new();
        if hint.is_none() {
            let score = rows.map_or(0., |rows| {
                (optimizer.scan_cost)(ScanEstimate {
                    rank: base_rank,
                    rows,
                    width,
                    column: None,
                    covering: false,
                    sort_rows,
                    row_goal: None,
                })
            });
            best.offer(score, base_rank, 0, (AccessStrategy::Base(base), false));
        }
        catalog.visit_indexes(&input.handle, |storage, meta| {
            if !allowed(meta.name) {
                return;
            }
            let column = &meta.column;
            let Some((rank, value)) = optimizer.index_rules.iter().find_map(|rule| {
                let (rank, key) = rule(&spec.filter, column)?;
                Some((rank, spec.index_search(primary, column, key)?))
            }) else {
                return;
            };
            let covering = matches!(value, IndexSearch::CoveringPoint { .. });
            let access = AccessStrategy::Index { storage, value };
            let ordered = goal.skips_sort(&access, column.unique);
            let score = rows.map_or(0., |rows| {
                (optimizer.scan_cost)(ScanEstimate {
                    sort_rows: if ordered { None } else { sort_rows },
                    row_goal: goal.row_goal(
                        ordered
                            && spec.filter.len() == 1
                            && matches!(rank, Rank::Equality | Rank::UniqueEquality),
                    ),
                    rank,
                    rows,
                    width: None,
                    column: Some(column),
                    covering,
                })
            });
            best.offer(score, rank, meta.id, (access, ordered));
        })?;
        if let Some((index @ AccessStrategy::Index { .. }, ordered)) = best.finish() {
            spec.skip_sort = ordered;
            return Ok(index);
        }
    }
    if hint.is_some_and(|h| h.force) {
        return Err(Unsupported.into());
    }
    if !allowed(b"PRIMARY") {
        base = PrimaryKeySelection::Full;
    }
    let access = AccessStrategy::Base(base);
    spec.skip_sort = goal.skips_sort(&access, false);
    Ok(access)
}
