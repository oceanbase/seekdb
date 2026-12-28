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

//! Decide which text inputs can be checked before execution.

use super::cast::{postgres_input, validate_array_syntax, validate_date};
use super::timestamp_input::validate_timestamp;
use crate::FunctionError;
use sql_types::{postgres::DateOrder, Oid};

/// Validate a literal even in an unevaluated branch. Read the session's
/// date order and zone history only when a calendar input needs them.
pub fn validate_literal(
    raw: &[u8],
    target: Oid,
    modifier: i32,
    temporal: impl FnOnce() -> Option<(DateOrder, bool)>,
) -> Result<(), FunctionError> {
    let text = || charset::decode_utf8(raw).map_err(|_| FunctionError::InvalidRow);
    match target {
        // Elements may need a domain check or a session at execution time.
        array if array.is_true_array() => validate_array_syntax(text()?, array),
        // Resolve relative times against the transaction clock at execution.
        Oid::TIME | Oid::TIME_WITH_TIME_ZONE if super::clock::is_now(text()?.trim()) => Ok(()),
        Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ => {
            let value = text()?;
            let Some((order, has_zone_history)) = temporal() else {
                return Ok(());
            };
            if target == Oid::DATE {
                validate_date(value, order)
            } else {
                validate_timestamp(value, target, order, has_zone_history)
            }
        }
        oid if oid.range_family().is_some() => postgres_input(text()?.to_owned(), oid, -1).map(drop),
        Oid::BOOL
        | Oid::INT2
        | Oid::INT4
        | Oid::INT8
        | Oid::BYTEA
        | Oid::XID
        | Oid::XID8
        | Oid::OID8
        | Oid::PG_SNAPSHOT
        | Oid::TXID_SNAPSHOT
        | Oid::OID
        | Oid::OID_VECTOR
        | Oid::INT2_VECTOR
        | Oid::PG_NDISTINCT
        | Oid::PG_DEPENDENCIES
        | Oid::FLOAT4
        | Oid::FLOAT8
        | Oid::NUMERIC
        | Oid::MONEY
        | Oid::PG_LSN
        | Oid::UUID
        | Oid::TID
        | Oid::JSON
        | Oid::JSONB
        | Oid::TSVECTOR
        | Oid::TSQUERY
        | Oid::JSONPATH
        | Oid::REGCONFIG
        | Oid::INTERVAL
        | Oid::TIME
        | Oid::TIME_WITH_TIME_ZONE
        | Oid::BIT
        | Oid::VARBIT
        | Oid::MACADDR
        | Oid::MACADDR8
        | Oid::POINT
        | Oid::LINE
        | Oid::LSEG
        | Oid::BOX
        | Oid::PATH
        | Oid::POLYGON
        | Oid::CIRCLE => {
            // Only interval parsing depends on the destination modifier.
            // Other typmods are applied when coercing the parsed value.
            let modifier = if target == Oid::INTERVAL {
                modifier
            } else {
                -1
            };
            postgres_input(text()?.to_owned(), target, modifier).map(drop)
        }
        _ => Ok(()),
    }
}
