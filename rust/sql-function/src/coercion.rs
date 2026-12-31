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

//! Coercions bind SQL descriptors and overflow policy once. They consume
//! just one slot, including conversions that need execution-time services.

use crate::{
    assignment::{self, Assignment, AssignmentContext},
    conversion,
};
use crate::{FunctionContext, FunctionError as Error};
use charset::TextCollation;
use sql_types::SqlType;
use values::OverflowPolicy;
use values::ScalarValue;

pub struct Coercion {
    pub source: SqlType,
    pub action: Action,
}

pub enum Action {
    BinaryCast(SqlType),
    Convert(SqlType),
    Collate(SqlType),
    Assign(Assignment, OverflowPolicy),
    ToBinary,
    ConvertCharset(TextCollation),
}

impl Coercion {
    pub fn apply(
        &self,
        value: ScalarValue,
        functions: &FunctionContext<'_>,
        assignment: &AssignmentContext<'_>,
    ) -> Result<ScalarValue, Error> {
        let input = &self.source;
        match &self.action {
            Action::BinaryCast(destination) => conversion::binary_cast(value, input, destination),
            Action::Convert(destination)
                if destination.record_fields() == Some(&[]) && input.record_fields().is_some() =>
            {
                Ok(value.with_record_type(input)?)
            }
            Action::Convert(destination) => {
                conversion::convert_value(functions, value, input, destination)
            }
            Action::Collate(target) => {
                if !value.is_null() && input.text_collation() != target.text_collation() {
                    return Err(Error::TypeMismatch);
                }
                value.validate_type(target)?;
                Ok(value)
            }
            Action::Assign(action, overflow) => {
                action.apply(value, input, *overflow, functions, assignment)
            }
            Action::ToBinary => assignment::to_binary(value, input),
            Action::ConvertCharset(target) => {
                assignment::convert_charset(value, input, *target, assignment)
            }
        }
    }
}
