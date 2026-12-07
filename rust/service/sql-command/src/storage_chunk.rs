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

use sql_parser::{LiteralKind, Node, NodeKind};

const KIB: u64 = 1024;

#[derive(Clone, Copy)]
pub(crate) struct Limits {
    pub min_bytes: u64,
    pub max_bytes: u64,
}

#[derive(Clone, Copy)]
pub(crate) enum Error {
    JsonRequired,
    InvalidText,
    UnsignedRequired,
    Bounds,
}

pub(crate) struct JsonStorage<'a> {
    pub column: &'a [u8],
    pub chunk_size: Result<u64, Error>,
}

pub(crate) fn bind_json_storage(node: &Node, limits: Limits) -> Option<JsonStorage<'_>> {
    let syntax = node.json_storage()?;
    let chunk_size = syntax
        .chunks
        .iter()
        .try_fold(0, |_, node| bind_chunk(node, limits));
    Some(JsonStorage {
        column: syntax.column.as_text(),
        chunk_size,
    })
}

pub(crate) fn bind_chunk(node: &Node, limits: Limits) -> Result<u64, Error> {
    let syntax = node.storage_chunk_value().ok_or(Error::UnsignedRequired)?;
    let literal = syntax.as_literal().ok_or(Error::UnsignedRequired)?;
    let kilobytes = if literal.kind == LiteralKind::String {
        let (digits, unit) = literal.text.split_at(
            literal
                .text
                .iter()
                .position(|byte| !byte.is_ascii_digit())
                .unwrap_or(literal.text.len()),
        );
        if literal.text.is_empty()
            || (!unit.is_empty()
                && !unit.eq_ignore_ascii_case(b"k")
                && !unit.eq_ignore_ascii_case(b"kb"))
        {
            return Err(Error::InvalidText);
        }
        unsigned_digits(digits)
    } else if matches!(
        syntax.kind(),
        NodeKind::Int | NodeKind::Uint | NodeKind::SampleInt
    ) {
        literal.integer
    } else {
        return Err(Error::UnsignedRequired);
    };
    if !(limits.min_bytes / KIB..=limits.max_bytes / KIB).contains(&kilobytes) {
        return Err(Error::Bounds);
    }
    Ok(kilobytes * KIB)
}

pub(crate) fn unsigned_digits(digits: &[u8]) -> u64 {
    digits.iter().fold(0u64, |value, byte| {
        value
            .saturating_mul(10)
            .saturating_add(u64::from(byte - b'0'))
    })
}
