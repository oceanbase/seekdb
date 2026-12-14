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

pub(super) struct NativeTemporalLiterals;

impl TemporalConverter for NativeTemporalLiterals {
    fn convert(&self, kind: TemporalKind, text: &[u8]) -> Result<TemporalValue, TemporalConversionError> {
        if !matches!(kind, TemporalKind::DateTime) {
            return Err(TemporalConversionError::Unavailable);
        }
        let digits = text
            .iter()
            .position(|&byte| byte == b'.')
            .map_or(0, |dot| text.len() - dot - 1);
        let Some(precision) = sql_types::LogicalType::check_fractional_seconds(digits as u64)
        else {
            return Ok(TemporalValue::Invalid);
        };
        let temporal = Temporal::parse_canonical_literal(
            text,
            sql_types::LogicalTypeId::DateTime,
            precision,
            DateRepresentation::Epoch,
            FractionalSecondsMode::Round,
        );
        Ok(match temporal {
            Some(Temporal::DateTime(Some(value))) => TemporalValue::Valid {
                value,
                scale: i16::from(precision),
            },
            _ => TemporalValue::Invalid,
        })
    }
}
