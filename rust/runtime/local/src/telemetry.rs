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

//! Durable state for the single startup telemetry delivery.

use crate::bridge::ffi::{Action, Aggregate, Compare};
use crate::records::{Assignment, Cell, Mutation, Predicate, Query, RowCursor, Schema};
use crate::Store;
use std::sync::Arc;

pub use crate::bridge::ffi::Schema as SchemaDescriptor;
pub use crate::records::Error;

const ID: usize = 0;
const PAYLOAD: usize = 1;
const SENT: usize = 2;

pub struct Delivery {
    pub payload: Vec<u8>,
    pub sent: bool,
}

pub struct Outbox<'a> {
    store: &'a kv::Store,
    record: Query,
}

impl<'a> Outbox<'a> {
    pub fn new(store: &'a Store, descriptor: &SchemaDescriptor) -> Result<Self, Error> {
        let store = store.kv().map_err(|_| Error::Invalid)?;
        let record = Query {
            table: Arc::new(Schema::from_descriptor(descriptor)?),
            columns: vec![PAYLOAD, SENT],
            predicates: vec![Predicate {
                column: ID,
                compare: Compare::Equal,
                values: vec![Cell::Integer(0)],
            }],
            order: None,
            limit: None,
            offset: 0,
            aggregate: Aggregate::None,
        };
        Ok(Self { store, record })
    }

    pub fn read(&self) -> Result<Option<Delivery>, Error> {
        let mut cursor = RowCursor::new(self.store, self.record.clone())?;
        let Some(mut row) = cursor.next_row()? else {
            return Ok(None);
        };
        match (row.pop(), row.pop()) {
            (Some(Cell::Integer(sent @ (0 | 1))), Some(Cell::Text(payload)))
                if !payload.is_empty() && row.is_empty() =>
            {
                Ok(Some(Delivery { payload, sent: sent == 1 }))
            }
            _ => Err(Error::Invalid),
        }
    }

    pub fn enqueue(&self, payload: Vec<u8>) -> Result<(), Error> {
        if payload.is_empty() {
            return Err(Error::Invalid);
        }
        self.write(Action::Insert, [
            (ID, Cell::Integer(0)),
            (PAYLOAD, Cell::Text(payload)),
            (SENT, Cell::Integer(0)),
        ])
    }

    pub fn acknowledge(&self) -> Result<(), Error> {
        self.write(Action::Update, [(SENT, Cell::Integer(1))])
    }

    fn write<const N: usize>(&self, action: Action, fields: [(usize, Cell); N]) -> Result<(), Error> {
        let mut tx = self.store.begin()?;
        let write = Mutation {
            action,
            query: self.record.clone(),
            assignments: fields
                .into_iter()
                .map(|(column, value)| Assignment { column, value, clamp_column: None })
                .collect(),
        };
        if write.execute(&mut tx)? != 1 {
            return Err(Error::Invalid);
        }
        tx.commit()?;
        Ok(())
    }
}
