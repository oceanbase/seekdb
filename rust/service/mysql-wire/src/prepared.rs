// Copyright (c) 2025 OceanBase.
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

use crate::codec::read_lenenc;

pub const PREPARE: u8 = 0x16;
pub const EXECUTE: u8 = 0x17;
pub const SEND_LONG_DATA: u8 = 0x18;
pub const CLOSE: u8 = 0x19;
pub const RESET: u8 = 0x1a;

pub const TINY: u8 = 1;
pub const SHORT: u8 = 2;
pub const LONG: u8 = 3;
pub const FLOAT: u8 = 4;
pub const DOUBLE: u8 = 5;
pub const NULL: u8 = 6;
pub const LONGLONG: u8 = 8;
pub const INT24: u8 = 9;
pub const YEAR: u8 = 13;
pub const DECIMAL: u8 = 246;
pub const BLOB: u8 = 252;
pub const VAR_STRING: u8 = 253;

#[derive(Clone, Copy)]
pub struct ParameterType {
    kind: u8,
    unsigned: bool,
}

#[derive(Clone, Copy)]
pub enum Parameter<'a> {
    Null,
    Signed(i64),
    Unsigned(u64),
    Float(f32),
    Double(f64),
    Decimal(&'a [u8]),
    Bytes(&'a [u8], bool),
}

pub enum ExecuteError {
    Malformed,
    Unsupported,
}

/// Parse the execute body after its statement ID. Commit new parameter types
/// only after the parameter payload has been consumed successfully.
pub fn execute<'a>(
    body: &'a [u8],
    count: usize,
    previous: &mut Vec<ParameterType>,
    long_data: impl Fn(usize) -> Option<&'a [u8]>,
) -> Result<Vec<Parameter<'a>>, ExecuteError> {
    use ExecuteError::{Malformed, Unsupported};

    let (&cursor, mut tail) = body.split_first().ok_or(Malformed)?;
    if cursor != 0 {
        return Err(Unsupported);
    }
    if fixed::<4>(&mut tail)? != 1u32.to_le_bytes() {
        return Err(Malformed);
    }
    if count == 0 {
        return tail.is_empty().then(Vec::new).ok_or(Malformed);
    }
    let (nulls, rest) = tail.split_at_checked(count.div_ceil(8)).ok_or(Malformed)?;
    let (&new_types, mut tail) = rest.split_first().ok_or(Malformed)?;
    let mut incoming = Vec::new();
    let types = match new_types {
        0 if previous.len() == count => previous.as_slice(),
        1 => {
            for _ in 0..count {
                let [kind, flags] = fixed::<2>(&mut tail)?;
                if flags & 0x7f != 0 {
                    return Err(Malformed);
                }
                incoming.push(ParameterType {
                    kind,
                    unsigned: flags != 0,
                });
            }
            &incoming
        }
        _ => return Err(Malformed),
    };
    let mut values = Vec::with_capacity(count);
    for (slot, ty) in types.iter().enumerate() {
        let value = if let Some(data) = long_data(slot) {
            if !is_bytes(ty.kind) {
                return Err(Malformed);
            }
            from_bytes(ty.kind, data)
        } else if nulls[slot / 8] & (1 << (slot % 8)) != 0 || ty.kind == NULL {
            Parameter::Null
        } else {
            parameter(&mut tail, *ty)?
        };
        values.push(value);
    }
    if !tail.is_empty() {
        return Err(Malformed);
    }
    if new_types == 1 {
        *previous = incoming;
    }
    Ok(values)
}

fn fixed<const N: usize>(tail: &mut &[u8]) -> Result<[u8; N], ExecuteError> {
    let (bytes, rest) = tail.split_at_checked(N).ok_or(ExecuteError::Malformed)?;
    *tail = rest;
    Ok(bytes.try_into().expect("fixed width"))
}

fn is_bytes(kind: u8) -> bool {
    matches!(kind, 0 | 15 | DECIMAL | 249..=254)
}

fn from_bytes(kind: u8, bytes: &[u8]) -> Parameter<'_> {
    match kind {
        0 | DECIMAL => Parameter::Decimal(bytes),
        _ => Parameter::Bytes(bytes, matches!(kind, 249..=252)),
    }
}

fn parameter<'a>(tail: &mut &'a [u8], ty: ParameterType) -> Result<Parameter<'a>, ExecuteError> {
    let (signed, unsigned) = match ty.kind {
        TINY => {
            let [n] = fixed(tail)?;
            (i64::from(n as i8), u64::from(n))
        }
        SHORT | YEAR => {
            let n = u16::from_le_bytes(fixed(tail)?);
            (i64::from(n as i16), u64::from(n))
        }
        LONG | INT24 => {
            let n = u32::from_le_bytes(fixed(tail)?);
            (i64::from(n as i32), u64::from(n))
        }
        LONGLONG => {
            let n = u64::from_le_bytes(fixed(tail)?);
            (n as i64, n)
        }
        FLOAT => return Ok(Parameter::Float(f32::from_le_bytes(fixed(tail)?))),
        DOUBLE => return Ok(Parameter::Double(f64::from_le_bytes(fixed(tail)?))),
        kind if is_bytes(kind) => {
            let (length, prefix) = read_lenenc(tail, 0).ok_or(ExecuteError::Malformed)?;
            let length = usize::try_from(length).map_err(|_| ExecuteError::Malformed)?;
            let (bytes, rest) = tail[prefix..]
                .split_at_checked(length)
                .ok_or(ExecuteError::Malformed)?;
            *tail = rest;
            return Ok(from_bytes(kind, bytes));
        }
        _ => return Err(ExecuteError::Unsupported),
    };
    Ok(if ty.unsigned {
        Parameter::Unsigned(unsigned)
    } else {
        Parameter::Signed(signed)
    })
}
