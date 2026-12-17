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

//! Split a PostgreSQL record without losing quoted empty strings or escapes.
use super::Error;

pub fn parse(input: &[u8]) -> Result<Vec<Option<Vec<u8>>>, Error> {
    sql_types::postgres::record::parse(input).map_err(|_| Error::InvalidRow)
}

/// The persisted fields are in live attribute order. The projection maps
/// new fields back to old positions by attnum. Added fields are NULL.
pub fn project(bytes: &[u8], width: usize, projection: &[Option<usize>]) -> Result<Vec<u8>, Error> {
    let fields = if width == 0 && bytes == b"()" {
        Vec::new()
    } else {
        parse(bytes)?
    };
    if fields.len() != width {
        return Err(Error::InvalidRow);
    }
    let mut out = vec![b'('];
    for (i, slot) in projection.iter().enumerate() {
        if i != 0 {
            out.push(b',');
        }
        let Some(slot) = slot else { continue };
        if let Some(data) = fields.get(*slot).ok_or(Error::InvalidRow)? {
            append(&mut out, data);
        }
    }
    out.push(b')');
    Ok(out)
}

/// For each column type, paths from the outer record to fields of the
/// changed type. An empty path means the column itself needs projection.
pub type RecordPaths =
    std::collections::BTreeMap<sql_types::postgres::Oid, std::collections::BTreeSet<Vec<usize>>>;

pub fn project_nested(
    bytes: &[u8],
    path: &[usize],
    width: usize,
    projection: &[Option<usize>],
) -> Result<Vec<u8>, Error> {
    let Some((&slot, rest)) = path.split_first() else {
        return project(bytes, width, projection);
    };
    let mut fields = parse(bytes)?;
    let Some(field) = fields.get_mut(slot).ok_or(Error::InvalidRow)? else {
        return Ok(bytes.to_vec());
    };
    *field = project_nested(field, rest, width, projection)?;
    let mut out = vec![b'('];
    for (i, item) in fields.into_iter().enumerate() {
        if i != 0 {
            out.push(b',');
        }
        if let Some(data) = item {
            append(&mut out, &data);
        }
    }
    out.push(b')');
    Ok(out)
}

pub fn append(out: &mut Vec<u8>, data: &[u8]) {
    if data.is_empty()
        || data
            .iter()
            .any(|b| b.is_ascii_whitespace() || matches!(*b, b',' | b'(' | b')' | b'"' | b'\\'))
    {
        out.push(b'"');
        for b in data {
            if matches!(*b, b'"' | b'\\') {
                out.push(*b)
            }
            out.push(*b);
        }
        out.push(b'"');
    } else {
        out.extend_from_slice(data)
    }
}
