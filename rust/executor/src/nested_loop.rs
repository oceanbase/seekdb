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

use std::num::NonZeroUsize;

use crate::BatchSource;

/// Keeps a probe open across output batches. A new outer row is requested
/// only after all matches for the preceding row have been consumed.
pub(crate) struct IndexNestedLoop<O, P, I> {
    outer: O,
    probe: P,
    inner: Option<I>,
}

impl<O, P, I> IndexNestedLoop<O, P, I> {
    pub fn new(outer: O, probe: P) -> Self {
        Self {
            outer,
            probe,
            inner: None,
        }
    }
}

impl<O, P, I> BatchSource for IndexNestedLoop<O, P, I>
where
    O: BatchSource,
    P: FnMut(O::Row) -> Result<Option<I>, O::Error>,
    I: BatchSource<Error = O::Error>,
{
    type Row = I::Row;
    type Error = O::Error;

    fn next_batch(
        &mut self,
        max_rows: NonZeroUsize,
    ) -> Result<Option<Vec<Self::Row>>, Self::Error> {
        loop {
            if let Some(inner) = &mut self.inner {
                if let Some(rows) = inner.next_batch(max_rows)? {
                    return Ok(Some(rows));
                }
                self.inner = None;
            }
            let Some(mut batch) = self.outer.next_batch(NonZeroUsize::MIN)? else {
                return Ok(None);
            };
            self.inner = (self.probe)(batch.pop().expect("positive pull returned an empty batch"))?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Scan;

    #[test]
    fn preserves_both_cursors_across_short_and_full_batches() {
        let mut keys = [None, Some((1, 5)), Some((2, 0)), Some((3, 3))].into_iter();
        let outer = Scan(|| Ok::<_, ()>(keys.next()));
        let mut join = IndexNestedLoop::new(outer, |key: Option<(i32, i32)>| {
            Ok(key.map(|(key, count)| {
                let mut matches = (0..count).map(move |value| (key, value));
                Scan(move || Ok(matches.next()))
            }))
        });
        let mut rows = Vec::new();
        for limit in [2, 1, 3, 1, 4] {
            let batch = join
                .next_batch(NonZeroUsize::new(limit).unwrap())
                .unwrap()
                .unwrap();
            assert!((1..=limit).contains(&batch.len()));
            rows.extend(batch);
        }
        assert_eq!(
            rows,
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
        assert_eq!(join.next_batch(NonZeroUsize::MIN), Ok(None));
    }
}
