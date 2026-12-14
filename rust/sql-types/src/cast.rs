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

/// CAST options that cannot be recovered from the result declaration.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CastTarget {
    Standard,
    DecimalZeroPrecision,
    String {
        kind: StringCastKind,
        length: CastLength,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CastLength {
    Omitted,
    Zero,
    Explicit,
}

/// Validated syntax, retained only while the input or its context is unknown.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CastSyntax {
    Integer(crate::LogicalTypeId),
    Decimal {
        precision: u8,
        scale: u8,
        zero_precision: bool,
    },
    Float {
        precision: u8,
    },
    Double,
    Json,
    Temporal {
        kind: TemporalCastKind,
        scale: i16,
    },
    String {
        length: i32,
        kind: StringCastKind,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StringCastKind {
    Char,
    Binary,
    BinaryOperator,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TemporalCastKind {
    Date,
    DateTime,
    Time,
    Year,
}

/// The explicitly supplied arguments of a scalar CAST target.
#[derive(Clone, Copy)]
pub enum CastDeclaration {
    Integer(crate::LogicalTypeId),
    Decimal {
        precision: Option<u64>,
        scale: Option<u64>,
    },
    Float {
        precision: u64,
    },
    Double,
    Json,
    Temporal {
        kind: TemporalCastKind,
        scale: u64,
    },
    String {
        length: Option<u32>,
        kind: StringCastKind,
    },
}

impl CastDeclaration {
    pub fn bind(self) -> Option<CastSyntax> {
        let target = match self {
            Self::Integer(kind) => CastSyntax::Integer(kind.integer_id()?),
            Self::Decimal { precision, scale } => {
                let precision = precision.unwrap_or(10);
                let scale = scale.unwrap_or(0);
                if precision == 0 && scale != 0 {
                    return None;
                }
                let zero_precision = precision == 0;
                let precision = if zero_precision { 10 } else { precision };
                let (precision, scale) = crate::LogicalType::declare_decimal(precision, scale)
                    .ok()?
                    .decimal_parts()?;
                CastSyntax::Decimal {
                    precision,
                    scale,
                    zero_precision,
                }
            }
            Self::Float { precision } => {
                if precision > u64::from(f64::MANTISSA_DIGITS) {
                    return None;
                }
                CastSyntax::Float {
                    precision: precision as u8,
                }
            }
            Self::Double => CastSyntax::Double,
            Self::Json => CastSyntax::Json,
            Self::Temporal { kind, scale } => {
                if matches!(kind, TemporalCastKind::Time | TemporalCastKind::DateTime) && scale > 6
                {
                    return None;
                }
                CastSyntax::Temporal {
                    kind,
                    scale: scale.min(i16::MAX as u64) as i16,
                }
            }
            Self::String { length, kind } => {
                // The descriptor uses -1 for an omitted length or one beyond its signed range.
                let length = length
                    .and_then(|length| i32::try_from(length).ok())
                    .unwrap_or(-1);
                CastSyntax::String { length, kind }
            }
        };
        Some(target)
    }
}

impl CastSyntax {
    pub fn target(self) -> CastTarget {
        match self {
            Self::Decimal {
                zero_precision: true,
                ..
            } => CastTarget::DecimalZeroPrecision,
            Self::String { kind, length } => CastTarget::String {
                kind,
                length: match length {
                    ..=-1 => CastLength::Omitted,
                    0 => CastLength::Zero,
                    _ => CastLength::Explicit,
                },
            },
            _ => CastTarget::Standard,
        }
    }
}
