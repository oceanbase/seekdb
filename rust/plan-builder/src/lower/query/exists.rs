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

//! Choose between building a set of inner keys and probing an index for
//! each candidate. EXISTS beneath OR must retain its boolean result.
use super::PlanCatalog;
use physical_plan::{
    HeapFetch, IndexSearch, Operator as Node, ProbeKind, ScalarProbe, ScanAccess, TupleSearch,
};
use query::Comparison;

use optimizer::physical_planner::apply::{Existence, ProbeBuild};

pub(super) fn bind<C: PlanCatalog>(
    choice: &Existence,
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    probes: &mut [ScalarProbe<C::Table, C::Index>],
) -> Result<(), C::Error> {
    let Existence::Indexed {
        outer: restriction,
        inner: lookup,
    } = choice
    else {
        return Ok(());
    };
    let [
        ScalarProbe {
            input: Node::Scan { table, access },
            kind,
            ..
        },
    ] = probes
    else {
        return Err(super::Unsupported.into());
    };
    let ProbeKind::IntegerExists {
        outer,
        strategy: physical_plan::ExistsStrategy::HashInner,
        ..
    } = *kind
    else {
        return Err(super::Unsupported.into());
    };
    let Node::Scan {
        table: lhs,
        access: path,
    } = root
    else {
        return Err(super::Unsupported.into());
    };
    if let Some(restriction) = restriction {
        *path = ScanAccess::Secondary {
            index: catalog.bind_index(lhs, restriction.index)?,
            key: IndexSearch::Tuple(TupleSearch {
                bound: vec![values::ScalarValue::bigint(restriction.value)],
                comparison: Comparison::Eq,
                bitmap: restriction.bitmap,
                heap: Some(if restriction.bitmap {
                    HeapFetch::BitmapPoints
                } else {
                    HeapFetch::Member {
                        position: 0,
                        covered: true,
                    }
                }),
            }),
        };
    }
    if let Some(lookup) = lookup {
        let key = if lookup.point {
            *kind = ProbeKind::Exists(None);
            IndexSearch::Outer {
                slot: outer,
                position: 0,
                covered: true,
            }
        } else {
            IndexSearch::Tuple(TupleSearch {
                heap: Some(HeapFetch::Member {
                    position: 0,
                    covered: true,
                }),
                bound: Vec::new(),
                comparison: Comparison::Eq,
                bitmap: false,
            })
        };
        *access = ScanAccess::Secondary {
            index: catalog.bind_index(table, lookup.index)?,
            key,
        };
    }
    Ok(())
}

/// Preserve the optimizer's selected leaf order and bind each probe
/// against the same authorized inner relation.
pub(super) fn partition<C: PlanCatalog>(
    leaves: Vec<(usize, ProbeBuild)>,
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
) -> Result<(), C::Error> {
    use physical_plan::{ExistsStrategy, PrimaryKeySelection, PrimaryScan};
    let Node::Filter { input, predicates } = root else {
        return Err(super::Unsupported.into());
    };
    let Node::ScalarApply { outer, probes } = &**input else {
        return Err(super::Unsupported.into());
    };
    let [
        ScalarProbe {
            input: probe,
            kind:
                ProbeKind::IntegerExists {
                    outer: left,
                    inner: right,
                    strategy: ExistsStrategy::HashInner,
                },
            scope: physical_plan::ProbeScope::Row,
        },
    ] = probes.as_slice()
    else {
        return Err(super::Unsupported.into());
    };
    let (Some(table), Some(inner)) = (
        super::shape::full_scan(outer),
        super::shape::full_scan(probe),
    ) else {
        return Err(super::Unsupported.into());
    };
    let scan = |table| Node::Scan {
        table,
        access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
    };
    let children = leaves
        .into_iter()
        .map(|(position, build)| {
            let leaf = catalog.bind_leaf(table, position)?;
            let inner = catalog.bind_probe(inner)?;
            let strategy = match build {
                ProbeBuild::Rescan => ExistsStrategy::Rescan,
                ProbeBuild::HashInner => ExistsStrategy::HashInner,
            };
            let local = ScalarProbe {
                input: scan(inner),
                scope: physical_plan::ProbeScope::Row,
                kind: ProbeKind::IntegerExists {
                    outer: *left,
                    inner: *right,
                    strategy,
                },
            };
            Ok(Node::Filter {
                input: Box::new(Node::ScalarApply {
                    outer: Box::new(scan(leaf)),
                    probes: vec![local],
                }),
                predicates: predicates.clone(),
            })
        })
        .collect::<Result<Vec<_>, C::Error>>()?;
    *root = Node::Append { children };
    Ok(())
}
