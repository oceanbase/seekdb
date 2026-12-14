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

use binding::{TemporalConversionError, TemporalConverter, TemporalKind, TemporalValue};
use row_data::{DateRepresentation, FractionalSecondsMode, Temporal};
use sql_types::{FractionalSecondsPrecision, TemporalType};

/// Capture once per statement so every row and partition bound uses the same time.
pub(super) fn statement_timestamp() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};

    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => i64::try_from(elapsed.as_micros()).unwrap_or(i64::MAX),
        Err(before) => -i64::try_from(before.duration().as_micros()).unwrap_or(i64::MAX),
    }
}

pub(super) struct NativeTemporalLiterals;

impl TemporalConverter for NativeTemporalLiterals {
    fn convert(&self, kind: TemporalKind, text: &[u8]) -> Result<TemporalValue, TemporalConversionError> {
        if matches!(kind, TemporalKind::Date) {
            return Ok(match Temporal::parse_canonical_literal(
                text, TemporalType::Date, DateRepresentation::Epoch, FractionalSecondsMode::Round,
            ) {
                Some(Temporal::Date(Some(days))) => TemporalValue::Valid { value: i64::from(days), scale: 0 },
                _ => TemporalValue::Invalid,
            });
        }
        if !matches!(kind, TemporalKind::DateTime) {
            return Err(TemporalConversionError::Unavailable);
        }
        let digits = text.iter().position(|&byte| byte == b'.').map_or(0, |dot| text.len() - dot - 1);
        let Some(precision) = FractionalSecondsPrecision::new(digits as u64) else { return Ok(TemporalValue::Invalid) };
        let temporal = Temporal::parse_canonical_literal(
            text, TemporalType::DateTime(precision), DateRepresentation::Epoch, FractionalSecondsMode::Round,
        );
        Ok(match temporal {
            Some(Temporal::DateTime(Some(value))) => TemporalValue::Valid { value, scale: i16::from(precision.digits()) },
            _ => TemporalValue::Invalid,
        })
    }
}
