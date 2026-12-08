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

mod retrieval;
pub use retrieval::{CandidateLookup, FulltextSource};

mod access;
mod execute;
mod operators;
pub use execute::{execute, Cursor, PartitionReader, StatementReader};

mod gather;
use gather::with_partitions;

use physical_plan::Projection;
use row_data::{Row, Value};
use scalar::Error;

fn project<'a>(plan: &'a Projection, row: &'a (impl Row + ?Sized), parameters: &'a [Value]) -> impl Iterator<Item = Result<Value, Error>> + 'a {
    plan.projection.iter().map(|&column| plan.expressions.evaluate_row_with_parameters(column, row, parameters))
}

use std::num::NonZeroUsize;

pub trait BatchSource {
    type Row;
    type Error;

    fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<Self::Row>>, Self::Error>;
}

impl<S: BatchSource + ?Sized> BatchSource for Box<S> {
    type Row = S::Row;
    type Error = S::Error;

    fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<Self::Row>>, Self::Error> {
        (**self).next_batch(max_rows)
    }
}

/// The storage callback advances until it produces one qualifying output or reaches EOF.
struct Scan<F>(F);

impl<F, R, E> BatchSource for Scan<F>
where
    F: FnMut() -> Result<Option<R>, E>,
{
    type Row = R;
    type Error = E;

    fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<R>>, E> {
        let mut rows = Vec::new();
        while rows.len() < max_rows.get() {
            match self.0()? {
                Some(row) => rows.push(row),
                None => break,
            }
        }
        Ok((!rows.is_empty()).then_some(rows))
    }
}

struct Limit<S> {
    input: Option<S>,
    remaining: u64,
}

impl<S> Limit<S> {
    pub fn new(input: S, remaining: u64) -> Self {
        Self { input: (remaining != 0).then_some(input), remaining }
    }
}

impl<S: BatchSource> BatchSource for Limit<S> {
    type Row = S::Row;
    type Error = S::Error;

    fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<Self::Row>>, Self::Error> {
        let Some(input) = &mut self.input else { return Ok(None) };
        let request = max_rows.min(NonZeroUsize::new(usize::try_from(self.remaining).unwrap_or(usize::MAX)).unwrap());
        let rows = input.next_batch(request)?;
        if let Some(rows) = &rows {
            self.remaining -= rows.len() as u64;
        }
        if rows.is_none() || self.remaining == 0 {
            self.input = None;
        }
        Ok(rows)
    }
}

mod nested_loop;
use nested_loop::IndexNestedLoop;

struct FilterProject<'a, S: ?Sized, F> {
    pub input: &'a mut S,
    pub evaluate: F,
}

impl<S, F, R> BatchSource for FilterProject<'_, S, F>
where
    S: BatchSource + ?Sized,
    F: FnMut(S::Row) -> Result<Option<R>, S::Error>,
{
    type Row = R;
    type Error = S::Error;

    fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<R>>, S::Error> {
        while let Some(batch) = self.input.next_batch(max_rows)? {
            let mut result = Vec::new();
            for row in batch {
                if let Some(row) = (self.evaluate)(row)? {
                    result.push(row);
                }
            }
            if !result.is_empty() {
                return Ok(Some(result));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selective_limit_stops_after_the_last_qualifying_row() {
        let mut reads = 0;
        {
            let mut input = Scan(|| {
                reads += 1;
                Ok::<_, ()>(Some(reads))
            });
            let filter = FilterProject {
                input: &mut input,
                evaluate: |row| Ok((row % 3 == 0).then_some(row)),
            };
            let mut limit = Limit::new(filter, 2);
            let request = NonZeroUsize::new(64).unwrap();
            assert_eq!(limit.next_batch(request), Ok(Some(vec![3])));
            assert_eq!(limit.next_batch(request), Ok(Some(vec![6])));
            assert_eq!(limit.next_batch(request), Ok(None));
        }
        assert_eq!(reads, 6);
    }
}

mod write;
pub use write::{execute_write, StatementWriter};
