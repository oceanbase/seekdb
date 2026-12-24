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

use crate::plan::{PrimaryKeyOperand, PrimaryKeySelection};
use std::ops::Bound;

/// Bounds resolved for one parameter set on a statement snapshot.
#[derive(Clone, Copy)]
pub enum ScanBounds<'key> {
    /// A secondary lookup has already encoded the complete base key.
    Encoded(&'key [u8]),
    /// Complete primary key, in declaration order, before storage encoding.
    Point(&'key [crate::expression::ScalarValue]),
    Full,
    PrimaryKey(i64),
    PrimaryRange { first: i64, last: i64 },
}

fn resolve_key(
    key: PrimaryKeyOperand,
    parameters: &[crate::expression::ScalarValue],
) -> Result<Option<i64>, crate::expression::Error> {
    match key {
        PrimaryKeyOperand::Signed(value) => Ok(Some(value)),
        PrimaryKeyOperand::Parameter(slot) => Ok(parameters
            .get(slot)
            .ok_or(crate::expression::Error::MissingInput)?
            .as_i64()?),
    }
}

pub(super) fn resolve(
    access: PrimaryKeySelection,
    parameters: &[crate::expression::ScalarValue],
) -> Result<Option<ScanBounds<'static>>, crate::expression::Error> {
    match access {
        PrimaryKeySelection::Full => Ok(Some(ScanBounds::Full)),
        PrimaryKeySelection::Point(key) => Ok(resolve_key(key, parameters)?.map(ScanBounds::PrimaryKey)),
        PrimaryKeySelection::Range { lower, upper } => {
            // Storage ranges are inclusive. NULL and open bounds beyond
            // the signed domain cannot match any row.
            let endpoint = |bound, default, step| match bound {
                Bound::Unbounded => Ok(Some(default)),
                Bound::Included(key) => resolve_key(key, parameters),
                Bound::Excluded(key) => resolve_key(key, parameters)
                    .map(|value| value.and_then(|n| n.checked_add(step))),
            };
            let (Some(first), Some(last)) = (
                endpoint(lower, i64::MIN, 1)?,
                endpoint(upper, i64::MAX, -1)?,
            ) else {
                return Ok(None);
            };
            Ok((first <= last).then_some(ScanBounds::PrimaryRange { first, last }))
        }
    }
}

pub(super) fn point<'a>(
    arguments: &[crate::plan::KeyArgument],
    parameters: &[crate::expression::ScalarValue],
    values: &'a mut Vec<crate::expression::ScalarValue>,
) -> Result<Option<ScanBounds<'a>>, crate::expression::Error> {
    use crate::plan::KeyArgument;
    values.reserve(arguments.len());
    for arg in arguments {
        let value = match arg {
            KeyArgument::Value(v) => v,
            KeyArgument::Parameter(index) => parameters.get(*index).ok_or(crate::expression::Error::MissingInput)?,
        };
        if value.is_null() { return Ok(None); }
        values.push(value.clone());
    }
    Ok(Some(ScanBounds::Point(values)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Bound::{Excluded, Included, Unbounded};
    use PrimaryKeyOperand::{Parameter, Signed};

    #[test]
    fn signed_ranges_intersect_the_representable_domain() {
        let range = |lower, upper, params: &[crate::expression::ScalarValue]| {
            resolve(PrimaryKeySelection::Range { lower, upper }, params).unwrap().map(|bounds| {
                let ScanBounds::PrimaryRange { first, last } = bounds else { panic!("expected range") };
                first..=last
            })
        };
        assert_eq!(range(Excluded(Signed(i64::MAX)), Unbounded, &[]), None);
        assert_eq!(range(Unbounded, Excluded(Signed(i64::MIN)), &[]), None);
        assert_eq!(range(Included(Signed(i64::MAX)), Unbounded, &[]), Some(i64::MAX..=i64::MAX));
        assert_eq!(range(Unbounded, Included(Signed(i64::MIN)), &[]), Some(i64::MIN..=i64::MIN));
        assert_eq!(range(Excluded(Parameter(0)), Unbounded, &[crate::expression::ScalarValue::NULL]), None);
        let params = [crate::expression::ScalarValue::bigint(-3), crate::expression::ScalarValue::bigint(4)];
        assert_eq!(range(Excluded(Parameter(0)), Excluded(Parameter(1)), &params), Some(-2..=3));
    }
}
