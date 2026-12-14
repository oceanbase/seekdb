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

use crate::execute::{Pull, Run};
use crate::memory::{row_bytes, MemoryBudget};
use crate::{BatchSource, MemoryLimit};
use values::{ColumnarBatch, ColumnarBatchWriter, ScalarValue, Vector};
use scalar::{Error, InputSlot};
use std::num::NonZeroUsize;

/// Retain one outer row until the corresponding probe is exhausted. Its
/// values are broadcast over each batch of matches.
pub(super) fn join<S, E>(
    outer: &mut Pull<'_, E>,
    slot: InputSlot,
    mut probe: impl FnMut(&ScalarValue) -> Result<S, E>,
    budget: &MemoryBudget,
    run: &mut Run<'_, E>,
) -> Result<(), E>
where
    S: BatchSource<Row = Vec<ScalarValue>, Error = E>,
    E: From<Error> + From<MemoryLimit>,
{
    let mut inner: Option<S> = None;
    let mut held = Vec::<ScalarValue>::new();
    let mut reservation = budget.reserve();
    run(&mut |max| loop {
        if let Some(source) = &mut inner {
            if let Some(rows) = source.next_batch(max)? {
                let batch = ColumnarBatch::from_rows(rows).map_err(Error::from)?;
                let n = batch.row_count();
                let mut out = ColumnarBatchWriter::new(n, held.len() + batch.column_count());
                for (dst, value) in held.iter().enumerate() {
                    out.attach(dst, Vector::constant(value.clone(), n))
                        .map_err(Error::from)?;
                }
                for i in 0..batch.column_count() {
                    out.forward(held.len() + i, &batch, i)
                        .map_err(Error::from)?;
                }
                return Ok(Some(out.finish().map_err(Error::from)?));
            }
            inner = None;
            held = Vec::new();
            reservation.resize(0)?;
        }
        let Some(batch) = outer(NonZeroUsize::MIN)? else {
            return Ok(None);
        };
        let key = batch
            .column(slot.0)
            .and_then(|col| col.get_value(0))
            .map_err(Error::from)?;
        if key.is_null() {
            continue;
        }
        held = batch
            .row(0)
            .and_then(|row| row.to_owned_row())
            .map_err(Error::from)?
            .into_values();
        reservation.resize(row_bytes(&held))?;
        inner = Some(probe(&key)?);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Scan;

    #[derive(Debug)]
    struct TestError;
    impl From<Error> for TestError {
        fn from(_: Error) -> Self {
            Self
        }
    }
    impl From<MemoryLimit> for TestError {
        fn from(_: MemoryLimit) -> Self {
            Self
        }
    }

    #[test]
    fn preserves_both_cursors_across_short_and_full_batches() {
        let mut keys = [
            ScalarValue::NULL,
            ScalarValue::bigint(1),
            ScalarValue::bigint(2),
            ScalarValue::bigint(3),
        ]
        .into_iter();
        let mut outer = |_| {
            Ok::<_, TestError>(
                keys.next()
                    .map(|v| ColumnarBatch::from_rows(vec![vec![v]]).unwrap()),
            )
        };
        let mut result = Vec::new();
        join(
            &mut outer,
            InputSlot(0),
            |key| {
                let n = match key.view() {
                    values::ScalarValueView::Signed { value: 1, .. } => 5,
                    values::ScalarValueView::Signed { value: 2, .. } => 0,
                    values::ScalarValueView::Signed { value: 3, .. } => 3,
                    _ => panic!(),
                };
                let mut matches = 0..n;
                Ok(Scan(move || {
                    Ok(matches.next().map(|i| vec![ScalarValue::bigint(i)]))
                }))
            },
            &MemoryBudget::new(1 << 16, None),
            &mut |pull| {
                for limit in [2, 1, 3, 1, 4] {
                    let batch = pull(NonZeroUsize::new(limit).unwrap())?.unwrap();
                    assert!((1..=limit).contains(&batch.row_count()));
                    for row in 0..batch.row_count() {
                        result.push((
                            batch.column(0).unwrap().read_i64(row).unwrap().unwrap(),
                            batch.column(1).unwrap().read_i64(row).unwrap().unwrap(),
                        ));
                    }
                }
                assert!(pull(NonZeroUsize::MIN)?.is_none());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            result,
            [
                (1, 0),
                (1, 1),
                (1, 2),
                (1, 3),
                (1, 4),
                (3, 0),
                (3, 1),
                (3, 2)
            ]
        );
    }
}
