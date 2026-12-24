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

// Benchmark only. Accept the flat Int64/Binary layout from arrow_write,
// with one V5 message per call. The backing bytes never escape the call.
use crate::common::{bytes_score, score};
use arrow_schema::{DataType, Schema};
use values::ScalarValue;

struct Column<'a> {
    validity: &'a [u8],
    offsets: &'a [u8],
    values: &'a [u8],
}

fn offset(buf: &[u8], i: usize) -> usize {
    u32::from_le_bytes(buf[i * 4..][..4].try_into().unwrap()) as usize
}

pub fn read(data: &[u8], schema: &Schema, owned: bool) -> Option<i64> {
    let (prefix, payload) = data.split_at_checked(8)?;
    if prefix[..4] != [0xff; 4] {
        return None;
    }
    let (meta, body) = payload.split_at_checked(offset(prefix, 1))?;
    let message = arrow_ipc::root_as_message(meta).ok()?;
    let batch = message.header_as_record_batch()?;
    let nodes = batch.nodes()?;
    if message.version() != arrow_ipc::MetadataVersion::V5
        || message.bodyLength() != body.len() as i64
        || batch.compression().is_some()
        || batch.variadicBufferCounts().is_some()
        || nodes.len() != schema.fields().len()
        || !(1..=256).contains(&batch.length())
    {
        return None;
    }
    let n = batch.length() as usize;
    let mut buffers = batch.buffers()?.iter();
    let mut next = || {
        let b = buffers.next()?;
        let start = usize::try_from(b.offset()).ok()?;
        let len = usize::try_from(b.length()).ok()?;
        body.get(start..)?.get(..len)
    };
    let mut columns = Vec::with_capacity(nodes.len());
    for (field, node) in schema.fields().iter().zip(nodes.iter()) {
        let validity = next()?;
        if node.length() != batch.length()
            || !(0..=node.length()).contains(&node.null_count())
            || (!validity.is_empty() || node.null_count() != 0) && validity.len() < n.div_ceil(8)
        {
            return None;
        }
        let offsets = match field.data_type() {
            DataType::Int64 => &[][..],
            DataType::Binary => next()?.get(..4 * (n + 1))?,
            _ => return None,
        };
        let values = next()?;
        if offsets.is_empty() && values.len() < n * 8 {
            return None;
        }
        columns.push(Column {
            validity,
            offsets,
            values,
        });
    }
    if buffers.next().is_some() {
        return None;
    }
    let mut sum = 0;
    for i in 0..n {
        let mut row = if owned {
            Vec::with_capacity(columns.len())
        } else {
            Vec::new()
        };
        for c in &columns {
            if !c.validity.is_empty() && c.validity[i / 8] & (1 << (i % 8)) == 0 {
                if owned {
                    row.push(ScalarValue::NULL)
                } else {
                    sum -= 1
                }
            } else if c.offsets.is_empty() {
                let v = i64::from_le_bytes(c.values[i * 8..][..8].try_into().ok()?);
                if owned {
                    row.push(ScalarValue::bigint(v))
                } else {
                    sum += v
                }
            } else {
                let v = c
                    .values
                    .get(offset(c.offsets, i)..offset(c.offsets, i + 1))?;
                if owned {
                    row.push(ScalarValue::binary(v.into()))
                } else {
                    sum += bytes_score(v)
                }
            }
        }
        if owned {
            sum += score(&row, columns.len())
        }
    }
    Some(sum)
}
