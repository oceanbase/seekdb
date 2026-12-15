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
use values::Temporal;

pub(super) struct NativeTemporalLiterals;

impl TemporalConverter for NativeTemporalLiterals {
    fn convert(
        &self,
        kind: TemporalKind,
        text: &[u8],
    ) -> Result<TemporalValue, TemporalConversionError> {
        let scale = text.iter().position(|&c| c == b'.').map_or(0, |dot| {
            text[dot + 1..]
                .iter()
                .take_while(|b| b.is_ascii_digit())
                .count()
                .min(6) as u8
        });
        let target = match kind {
            TemporalKind::Date => types::LogicalType::DATE,
            TemporalKind::Time => types::LogicalType::time(scale.into()).expect("checked scale"),
            TemporalKind::DateTime => {
                types::LogicalType::datetime(scale.into()).expect("checked scale")
            }
        };
        let value =
            Temporal::parse_canonical_literal(text, &target).map_err(|error| match error {
                values::Error::TemporalOutOfRange => TemporalConversionError::OutOfRange,
                _ => TemporalConversionError::InvalidFormat,
            })?;
        Ok(TemporalValue {
            value: value.encoded(),
            scale,
        })
    }
}
