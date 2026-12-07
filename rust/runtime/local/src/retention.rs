// Copyright (c) 2026 OceanBase.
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

use std::sync::Arc;

use crate::bridge::ffi::{self, Action, Aggregate, Compare};
use crate::records::{Cell, Mutation, Predicate, Query, Schema};
use crate::Store;

pub use crate::records::Error;

pub fn prune_deadlock_history(
    store: &Store,
    descriptor: &ffi::Schema,
    report_time: usize,
    cutoff: i64,
    batch_size: usize,
) -> Result<(), Error> {
    let schema = Schema::from_descriptor(descriptor)?;
    let store = store.kv().map_err(|_| Error::Invalid)?;
    let mut tx = store.begin()?;
    Mutation {
        action: Action::Delete,
        query: Query {
            table: Arc::new(schema),
            columns: vec![],
            predicates: vec![Predicate {
                column: report_time,
                compare: Compare::Less,
                values: vec![Cell::Integer(cutoff)],
            }],
            order: Some(report_time),
            limit: Some(batch_size),
            offset: 0,
            aggregate: Aggregate::None,
        },
        assignments: vec![],
    }
    .execute(&mut tx)?;
    tx.commit()?;
    Ok(())
}
