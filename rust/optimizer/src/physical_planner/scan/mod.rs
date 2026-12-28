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
mod covering;
pub mod prepared;
pub use covering::{covering_point, CoveringPoint};

use super::search::{Alternatives, Step};
use crate::{LogicalOperator, Statistics};
use values::PrimaryKeySelection;

/// Store only a catalog identity and typed key, never an open index handle.
pub enum ScanStrategy {
    Primary(PrimaryKeySelection),
    IndexOnly {
        index: sql_types::Oid,
        value: values::ScalarValue,
    },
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
    Ok(base(catalog, root).map(|strategy| Alternatives::rule(Step::Scan(strategy))))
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
    Some(ScanStrategy::Primary(
        if path.allow_lookup && !filters.is_empty() {
            access::primary_access(&access::search_keys(filters), path.key)
        } else {
            PrimaryKeySelection::Full
        },
    ))
}
