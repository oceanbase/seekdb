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

//! Resolve correlated search arguments once when opening an index cursor.
use super::*;
use physical_expr::{with_standalone_context, ColumnEvaluation};

pub(super) fn nested<T, I>(join: &IndexNestedLoopJoin<T, I>, value: ScalarValue) -> IndexSearch {
    match join.suffix {
        Some(n) if !value.is_null() => IndexSearch::Tuple(physical_plan::TupleSearch {
            bound: vec![value, ScalarValue::bigint(i64::from(n))],
            heap: None,
            comparison: sql_types::postgres::Comparison::Eq,
            bitmap: false,
        }),
        _ => IndexSearch::Point(value),
    }
}

pub(super) fn endpoint<R: IndexReader>(
    reader: &R,
    storage: &R::Storage,
    probe: &R::Probe,
    bounds: &physical_plan::IndexEndpoint,
    outer: Option<&[ScalarValue]>,
    control: ExecContext<'_>,
) -> Result<Option<Row>, R::Error> {
    control.check()?;
    let mut resolved;
    let bounds = if let Some((slot, op)) = bounds.parameter {
        let value = outer
            .and_then(|row| row.get(slot.0))
            .ok_or(Error::MissingInput)?;
        let Some(value) = value.as_i64().map_err(Error::from)? else {
            return Ok(None);
        };
        resolved = bounds.clone();
        if !resolved.restrict(op, value) {
            return Ok(None);
        }
        &resolved
    } else {
        bounds
    };

    Ok(reader
        .index_endpoint(storage, probe, bounds)?
        .map(|value| vec![ScalarValue::bigint(value)]))
}

pub(super) fn keys(
    slots: &[physical_expr::InputSlot],
    outer: Option<&[ScalarValue]>,
) -> Result<std::collections::BTreeSet<i64>, Error> {
    let row = outer.ok_or(Error::MissingInput)?;
    // Each non-null key contributes its whole equal range once.
    // Equal outer values must not duplicate an inner tuple.
    let mut keys = std::collections::BTreeSet::new();
    for slot in slots {
        let value = row.get(slot.0).ok_or(Error::MissingInput)?;
        if let Some(value) = value.as_i64().map_err(Error::from)? {
            keys.insert(value);
        }
    }

    Ok(keys)
}

pub(super) fn member(value: i64) -> physical_plan::TupleSearch {
    physical_plan::TupleSearch {
        heap: Some(physical_plan::HeapFetch::Member {
            position: 0,
            covered: true,
        }),
        bound: vec![ScalarValue::bigint(value)],
        comparison: sql_types::postgres::Comparison::Eq,
        bitmap: false,
    }
}

pub(super) fn resolve<'a>(
    key: &'a IndexSearch,
    outer: Option<&[ScalarValue]>,
    resolved: &'a mut Option<IndexSearch>,
    skipped: impl FnOnce(),
) -> Result<Option<&'a IndexSearch>, Error> {
    let key = if let IndexSearch::OuterTuple { slots, covered } = key {
        let row = outer.ok_or(Error::MissingInput)?;
        let mut values = Vec::with_capacity(slots.len());
        for slot in slots {
            let value = row.get(slot.0).ok_or(Error::MissingInput)?;
            if value.is_null() {
                return Ok(None);
            }
            values.push(value.clone());
        }
        resolved.insert(IndexSearch::Tuple(physical_plan::TupleSearch {
            bound: values,
            comparison: sql_types::postgres::Comparison::Eq,
            heap: Some(if *covered {
                physical_plan::HeapFetch::CoveredPrefix
            } else {
                physical_plan::HeapFetch::Ordered
            }),
            bitmap: false,
        }))
    } else if let IndexSearch::OuterCoalesce(slots) = key {
        let row = outer.ok_or(Error::MissingInput)?;
        let mut value = None;
        for slot in slots {
            let candidate = row.get(slot.0).ok_or(Error::MissingInput)?;
            if !candidate.is_null() {
                value = Some(candidate.clone());
                break;
            }
        }
        let Some(value) = value else { return Ok(None) };
        resolved.insert(IndexSearch::Point(value))
    } else if let IndexSearch::OuterBitmapKeys(slots) = key {
        let row = outer.ok_or(Error::MissingInput)?;
        let mut values = Vec::with_capacity(slots.len());
        for slot in slots {
            let value = row.get(slot.0).ok_or(Error::MissingInput)?;
            if !value.is_null() && !values.contains(value) {
                values.push(value.clone());
            }
        }
        // Record an observed skip even if no execution of this scan
        // opens the bitmap cursor. Other invocations retain their totals.
        if values.is_empty() {
            skipped();
            return Ok(None);
        }
        resolved.insert(IndexSearch::Tuple(physical_plan::TupleSearch {
            heap: Some(physical_plan::HeapFetch::BitmapPoints),
            bound: values,
            comparison: sql_types::postgres::Comparison::Eq,
            bitmap: true,
        }))
    } else if let IndexSearch::OuterBitmap(slot) = key {
        let value = outer
            .and_then(|row| row.get(slot.0))
            .ok_or(Error::MissingInput)?;
        if value.is_null() {
            skipped();
            return Ok(None);
        }
        resolved.insert(IndexSearch::Tuple(physical_plan::TupleSearch {
            heap: Some(physical_plan::HeapFetch::BitmapPoints),
            bound: vec![value.clone()],
            comparison: sql_types::postgres::Comparison::Eq,
            bitmap: true,
        }))
    } else if let IndexSearch::OuterSigned { slot, comparison } = key {
        use sql_types::postgres::Comparison::*;
        let value = outer
            .and_then(|row| row.get(slot.0))
            .ok_or(Error::MissingInput)?;
        let Some(n) = value.as_i64().map_err(Error::from)? else {
            return Ok(None);
        };
        let limits = match comparison {
            Lt => n.checked_sub(1).map(|end| (i64::MIN, end)),
            Le => Some((i64::MIN, n)),
            Gt => n.checked_add(1).map(|start| (start, i64::MAX)),
            Ge => Some((n, i64::MAX)),
            _ => return Err(Error::InvalidProgram),
        };
        let Some((lower, upper)) = limits else {
            return Ok(None);
        };
        resolved.insert(IndexSearch::SignedRange { lower, upper })
    } else if let IndexSearch::OuterRange { slot, comparison } = key {
        let value = outer
            .and_then(|row| row.get(slot.0))
            .ok_or(Error::MissingInput)?;
        if value.is_null() {
            return Ok(None);
        }
        // Tuple lower bounds are inclusive. Advance a strict
        // integer bound by one, with an empty range at MAX.
        let (comparison, value) = if *comparison == sql_types::postgres::Comparison::Gt {
            let Some(next) = value
                .as_i64()
                .map_err(Error::from)?
                .and_then(|n| n.checked_add(1))
            else {
                return Ok(None);
            };
            (
                sql_types::postgres::Comparison::Ge,
                ScalarValue::bigint(next),
            )
        } else {
            (*comparison, value.clone())
        };
        resolved.insert(IndexSearch::Tuple(physical_plan::TupleSearch {
            heap: Some(physical_plan::HeapFetch::CoveredPrefix),
            bound: vec![value],
            comparison,
            bitmap: false,
        }))
    } else if let IndexSearch::Outer {
        slot,
        position,
        covered,
    } = key
    {
        let value = outer
            .and_then(|row| row.get(slot.0))
            .ok_or(Error::MissingInput)?;
        if value.is_null() {
            return Ok(None);
        }
        resolved.insert(if *position == 0 && !covered {
            IndexSearch::Point(value.clone())
        } else {
            IndexSearch::Tuple(physical_plan::TupleSearch {
                heap: Some(physical_plan::HeapFetch::Member {
                    position: *position,
                    covered: *covered,
                }),
                bound: vec![value.clone()],
                comparison: sql_types::postgres::Comparison::Eq,
                bitmap: false,
            })
        })
    } else {
        key
    };

    Ok(Some(key))
}

/// Prepare the same bitmap paths for borrowed and retained scans.
/// Only correlated probes need temporary tuple bounds.
pub(super) fn bitmap<'a, R: IndexReader>(
    reader: &R,
    base: &R::Storage,
    access: &'a ScanAccess<R::Index>,
    outer: Option<&[ScalarValue]>,
    bound: &'a mut Vec<physical_plan::TupleSearch>,
) -> Result<Vec<(R::Probe, &'a physical_plan::TupleSearch)>, R::Error> {
    use physical_plan::{HeapFetch, TupleSearch};
    match access {
        ScanAccess::BitmapProbes {
            intersection,
            paths,
        } => {
            let row = outer.ok_or(Error::MissingInput)?;
            with_standalone_context(|context| -> Result<(), Error> {
                let evaluation = ColumnEvaluation::values(row, &[], context);
                for (i, (_, expr)) in paths.iter().enumerate() {
                    let value = evaluation.value(expr)?;
                    let heap = if *intersection && i > 0 {
                        HeapFetch::BitmapIntersection
                    } else {
                        HeapFetch::BitmapPoints
                    };
                    bound.push(TupleSearch {
                        bound: if value.is_null() { vec![] } else { vec![value] },
                        comparison: sql_types::postgres::Comparison::Eq,
                        bitmap: true,
                        heap: Some(heap),
                    });
                }
                Ok(())
            })?;
            paths
                .iter()
                .zip(bound.iter())
                .map(|((index, _), key)| Ok((reader.prepare_index(base, index)?, key)))
                .collect()
        }
        ScanAccess::BitmapOr(paths) => paths
            .iter()
            .map(|(index, key)| Ok((reader.prepare_index(base, index)?, key)))
            .collect(),
        _ => Err(R::invalid_row()),
    }
}
