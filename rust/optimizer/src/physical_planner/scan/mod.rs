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
mod catalog;
pub use catalog::{AccessCatalog, OrderedIndex, ScanMetadata};
mod covering;
pub mod prepared;
pub use covering::{CoveringPoint, covering_point};

use super::search::{Alternatives, Step};
use crate::{LogicalOperator, Statistics};
use values::PrimaryKeySelection;

pub mod choose;
mod fulltext;
pub use fulltext::match_predicate;

/// No open cursor or physical column position is part of a candidate.
pub enum IndexKey {
    Tuple(values::TupleSearch),
    Point(values::ScalarValue),
    SignedRange { lower: i64, upper: i64 },
}

/// A leaf is relative to the selected, authorized parent binding.
pub struct LeafIndex {
    pub position: usize,
    pub index: sql_types::Oid,
    pub descending: bool,
    pub nulls_first: bool,
}

pub enum Extremum {
    Constant(values::ScalarValue),
    Merge(Vec<(bool, Vec<LeafIndex>)>),
    Endpoint {
        index: sql_types::Oid,
        bounds: values::IndexEndpoint<query::Expr>,
        hash: bool,
    },
}

pub(super) mod lateral;
pub struct OuterLookup {
    pub index: sql_types::Oid,
    pub(super) parameter: crate::path::OuterColumn,
}

pub enum AccessMethod {
    /// The parent row supplies the search value.
    Outer(OuterLookup),
    /// Only the cardinality of the input contributes to this projection.
    Multiplicity(sql_types::Oid),
    Extremum(Box<Extremum>),
    Base(PrimaryKeySelection),
    BitmapOr(Vec<super::join::projection::BitmapKey>),
    Point(Vec<values::KeyArgument>),
    ParallelScan,
    Index {
        storage: sql_types::Oid,
        value: IndexKey,
    },
    Fulltext {
        index: catalog_types::FulltextIndex,
        matched: query::FulltextMatch,
        output: u64,
    },
}

pub struct ParallelScan {
    pub leader_end: Option<i64>,
    pub splits: Vec<i64>,
}

pub struct ScanStrategy {
    pub gather: Option<choose::parallel::Gather>,
    pub access: AccessMethod,
    pub input_order: Vec<usize>,
    pub group_path: Vec<query::Expr>,
    pub group_sequence: Vec<usize>,
    pub consume_order: bool,
    pub consume_filter: bool,
}

impl ScanStrategy {
    /// Specialize a fresh plan only. A NULL key must retain the executor's
    /// empty-scan semantics, and the residual filter still sees the parameter.
    pub(super) fn specialize<C: Statistics>(&mut self, catalog: &C) {
        use values::PrimaryKeyOperand;
        let AccessMethod::Base(selection) = &mut self.access else { return };
        let specialize = |operand: &mut PrimaryKeyOperand| {
            if let PrimaryKeyOperand::Parameter(index) = *operand {
                if let Some(value) = catalog.custom_integer(index) {
                    *operand = PrimaryKeyOperand::Signed(value);
                }
            }
        };
        match selection {
            PrimaryKeySelection::Point(key) => specialize(key),
            PrimaryKeySelection::Range { lower, upper } => {
                use std::ops::Bound::{Excluded, Included};
                for bound in [lower, upper] {
                    if let Included(key) | Excluded(key) = bound { specialize(key); }
                }
            }
            PrimaryKeySelection::Full => {}
        }
    }

    pub fn primary(selection: PrimaryKeySelection) -> Self {
        Self {
            access: AccessMethod::Base(selection),
            gather: None,
            input_order: Vec::new(),
            group_path: Vec::new(),
            group_sequence: Vec::new(),
            consume_order: false,
            consume_filter: false,
        }
    }

    pub fn index_only(index: sql_types::Oid, value: values::ScalarValue) -> Self {
        Self {
            access: AccessMethod::Index {
                storage: index,
                value: IndexKey::Tuple(values::TupleSearch {
                    heap: None,
                    comparison: query::Comparison::Eq,
                    bound: vec![value],
                    bitmap: false,
                }),
            },
            ..Self::primary(PrimaryKeySelection::Full)
        }
    }
}

/// A serial table with no competing secondary index or partition binding.
pub struct BaseScan {
    pub key: Option<u64>,
    pub allow_lookup: bool,
}

/// Resolve ordinary key probes and full scans on the root input. More
/// complex scans require a catalog-specific descriptor for each index.
pub(crate) fn select<C: Statistics>(
    catalog: &C,
    root: &LogicalOperator<'_>,
    sample: bool,
) -> Result<Option<Alternatives>, C::Error> {
    if sample && catalog.sample_parameters() {
        if let Some(cost) = prepared::select(catalog, root)? {
            return Ok(Some(cost));
        }
    }
    Ok(base(catalog, root).map(|strategy| Alternatives::rule(Step::Scan(Box::new(strategy)))))
}

fn base<C: Statistics>(catalog: &C, root: &LogicalOperator<'_>) -> Option<ScanStrategy> {
    use LogicalOperator::*;
    let Project { input, columns, .. } = root else {
        return None;
    };
    if !columns
        .iter()
        .all(|item| matches!(item.expression, query::Expr::Column(_)))
    {
        return None;
    }
    let (source, filters): (_, &[query::Predicate]) = match input.as_ref() {
        Filter { input, predicates }
            if predicates.len() == 1
                && matches!(
                    predicates[0],
                    query::Predicate::Compare { .. } | query::Predicate::Between { .. }
                ) =>
        {
            (input.as_ref(), predicates)
        }
        source => (source, &[]),
    };
    let Scan {
        table, lock: None, ..
    } = source
    else {
        return None;
    };
    if table.sampling.is_some() || table.index_hints.is_some() || table.snapshot.is_some() {
        return None;
    }
    let Some(path) = catalog.base_scan(table) else {
        return None;
    };
    Some(ScanStrategy::primary(
        if path.allow_lookup && !filters.is_empty() {
            access::primary_access(&access::search_keys(filters), path.key)
        } else {
            PrimaryKeySelection::Full
        },
    ))
}
