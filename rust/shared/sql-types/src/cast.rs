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

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CastTarget {
    Integer(crate::IntegerType),
    Decimal { ty: crate::DecimalType, zero_precision: bool },
    Float { precision: u8 },
    Double,
    Json,
    Temporal { kind: TemporalCastKind, scale: i16 },
    String { length: i32, kind: StringCastKind },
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
