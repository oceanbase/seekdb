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

use crate::{FunctionContext, FunctionError, FunctionInfo};
use sql_types::{postgres::routines::NullBehavior, Oid, SqlType};
use values::{ScalarValue, ScalarValueView};

/// The evaluator owns the argument slots and finishes evaluating *all* of
/// them before invoke applies pg_proc's NULL policy.
pub struct FunctionCall<'call> {
    info: &'call FunctionInfo,
    arguments: &'call [ScalarValue],
    context: &'call FunctionContext<'call>,
}

impl FunctionInfo {
    pub fn invoke(
        &self,
        arguments: &[ScalarValue],
        context: &FunctionContext<'_>,
    ) -> Result<ScalarValue, FunctionError> {
        if arguments.len() != self.description.argument_types.len() {
            return Err(FunctionError::InvalidProgram);
        }
        if self.description.null_behavior == NullBehavior::Strict
            && arguments.iter().any(ScalarValue::is_null)
        {
            return Ok(ScalarValue::NULL);
        }
        #[cfg(any(test, feature = "test-support"))]
        crate::testing::record(|counts| counts.invoke += 1);
        (self.entry)(&FunctionCall {
            info: self,
            arguments,
            context,
        })
    }
}

impl<'call> FunctionCall<'call> {
    pub fn context(&self) -> &'call FunctionContext<'call> {
        self.context
    }

    pub fn arguments(&self) -> &'call [ScalarValue] {
        self.arguments
    }

    pub fn value(&self, index: usize) -> Result<&'call ScalarValue, FunctionError> {
        self.arguments
            .get(index)
            .ok_or(FunctionError::InvalidProgram)
    }

    pub fn argument_type(&self, index: usize) -> Result<&'call SqlType, FunctionError> {
        self.info
            .description
            .argument_types
            .get(index)
            .ok_or(FunctionError::InvalidProgram)
    }

    pub fn view(&self, index: usize) -> Result<ScalarValueView<'call>, FunctionError> {
        Ok(self.value(index)?.view(self.argument_type(index)?)?)
    }

    pub fn text(&self, index: usize) -> Result<&'call str, FunctionError> {
        let bytes = self
            .value(index)?
            .as_bytes()?
            .ok_or(FunctionError::TypeMismatch)?;
        std::str::from_utf8(bytes).map_err(|_| FunctionError::InvalidText)
    }

    pub fn int4(&self, index: usize) -> Result<i32, FunctionError> {
        let value = self
            .value(index)?
            .as_i64()?
            .ok_or(FunctionError::TypeMismatch)?;
        i32::try_from(value).map_err(|_| FunctionError::IntegerDomainOutOfRange)
    }

    pub fn is_null(&self, index: usize) -> Result<bool, FunctionError> {
        Ok(self.value(index)?.is_null())
    }

    pub fn return_type(&self) -> &'call SqlType {
        &self.info.description.return_type
    }

    pub fn input_collation(&self) -> Option<Oid> {
        self.info.description.input_collation
    }

    pub fn text_result(&self, text: String) -> Result<ScalarValue, FunctionError> {
        if text.len() > i32::MAX as usize {
            return Err(FunctionError::StringTooLong);
        }
        Ok(ScalarValue::bytes(
            self.return_type(),
            text.into_bytes().into(),
        )?)
    }
}
