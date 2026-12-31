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

//! Generated columns of a recursive UNION. Keys refer to the user columns
//! of the new row. Parent state is carried separately through the step.
use crate::{record, Error};
use sql_types::{postgres::{decode_text_array, encode_text_array}, Oid, SqlType};
use values::ScalarValue;

#[derive(Clone, Debug)]
pub struct TraversalKey {
    slots: Vec<usize>,
    fields: Vec<SqlType>,
    pub layout: SqlType,
}

impl TraversalKey {
    pub fn heap_bytes(&self) -> usize {
        self.slots.capacity() * size_of::<usize>()
            + self.fields.capacity() * size_of::<SqlType>()
            + self.layout.record_heap_bytes()
    }

    pub fn slots(&self) -> &[usize] { &self.slots }

    pub fn new(slots: Vec<usize>, mut fields: Vec<(String, SqlType)>, breadth: bool) -> Option<Self> {
        if slots.len() != fields.len() || slots.is_empty() { return None; }
        if breadth {
            fields.insert(0, ("*DEPTH*".into(), Oid::INT8.sql_type()));
        }
        let types = fields.iter().map(|(_, t)| t.clone()).collect();
        Some(Self { slots, fields: types, layout: SqlType::anonymous_record(fields)? })
    }

    fn entry(&self, row: &[ScalarValue], depth: Option<i64>) -> Result<ScalarValue, Error> {
        let mut fields: Vec<_> = depth.into_iter().map(ScalarValue::bigint).collect();
        for &slot in &self.slots {
            fields.push(row.get(slot).ok_or(Error::MissingInput)?.clone());
        }
        record::construct(fields, &self.fields)
    }

    fn append(&self, row: &[ScalarValue], prior: Option<&ScalarValue>) -> Result<(ScalarValue, bool), Error> {
        let mut path = match prior {
            None => Vec::new(),
            Some(value) => decode_text_array(&crate::type_output(value, Oid::RECORD_ARRAY)?)
                .ok_or(Error::InvalidText)?,
        };
        let entry = crate::type_output(&self.entry(row, None)?, Oid::RECORD)?;
        let mut repeated = false;
        for item in &path {
            if sql_function::record::field_order(item.as_bytes(), entry.as_bytes(), self.fields.iter())?.is_eq() {
                repeated = true;
                break;
            }
        }
        path.push(entry);
        let layouts = vec![self.layout.clone(); path.len()];
        Ok((ScalarValue::record_array(encode_text_array(path).into_bytes().into(), layouts), repeated))
    }
}

#[derive(Clone, Debug)]
pub struct Cycle {
    pub key: TraversalKey,
    pub marked: ScalarValue,
    pub unmarked: ScalarValue,
}

#[derive(Clone, Debug, Default)]
pub struct Traversal {
    pub search: Option<(TraversalKey, bool)>,
    pub cycle: Option<Cycle>,
}

impl Traversal {
    pub fn width(&self) -> usize {
        usize::from(self.search.is_some()) + 2 * usize::from(self.cycle.is_some())
    }

    /// Emit a closing row but never feed it into another recursive step.
    pub fn expandable(&self, row: &[ScalarValue]) -> bool {
        self.cycle.as_ref().is_none_or(|cycle| !cycle.marked.is_null()
            && !cycle.unmarked.is_null() && cycle.marked != cycle.unmarked
            && row.get(row.len().wrapping_sub(2)) == Some(&cycle.unmarked))
    }

    pub fn extend(&self, row: &mut Vec<ScalarValue>, parent: &[ScalarValue], depth: i64) -> Result<(), Error> {
        if let Some((key, breadth)) = &self.search {
            let sequence = if *breadth {
                key.entry(row, Some(depth))?
            } else {
                key.append(row, parent.first())?.0
            };
            row.push(sequence);
        }
        if let Some(cycle) = &self.cycle {
            let (path, repeated) = cycle.key.append(row, parent.last())?;
            row.push(if repeated { cycle.marked.clone() } else { cycle.unmarked.clone() });
            row.push(path);
        }
        Ok(())
    }
}
