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

use crate::info::ScalarHandler;
use crate::{FunctionContext, FunctionError, FunctionInfo};
use charset::{EncodingError, TextCollation};
use sql_types::{postgres::routines::NullBehavior, Oid, SqlType};
use std::borrow::Cow;
use values::{ScalarValue, ScalarValueView};

/// The evaluator owns the argument slots and finishes evaluating *all* of
/// them before invoke applies pg_proc's NULL policy.
pub(crate) struct FunctionCall<'call> {
    pub(crate) info: &'call FunctionInfo,
    element: Option<&'call SqlType>,
    arguments: &'call [ScalarValue],
    context: &'call FunctionContext<'call>,
}

type BinaryHandler =
    fn(&FunctionInfo, &ScalarValue, &ScalarValue) -> Result<ScalarValue, FunctionError>;

type PairHandler = fn(
    &FunctionInfo,
    &ScalarValue,
    &ScalarValue,
    &FunctionContext<'_>,
) -> Result<ScalarValue, FunctionError>;

/// Resolve the two-argument calling convention at registration. A general
/// function borrows a slice and needs an adapter for separate operands.
/// A binary function accepts just a pair, including from the slice API.
#[derive(Clone, Copy)]
pub(crate) struct ScalarFunction {
    general: Option<ScalarHandler>,
    pair: PairHandler,
}

impl ScalarFunction {
    pub(crate) const fn general(entry: ScalarHandler) -> Self {
        Self { general: Some(entry), pair: FunctionInfo::invoke_general_pair }
    }

    pub(crate) const fn binary(pair: PairHandler) -> Self {
        Self { general: None, pair }
    }

    pub(crate) fn requires_pair(self) -> bool {
        self.general.is_none()
    }
}

impl FunctionInfo {
    #[inline]
    pub fn invoke(
        &self,
        arguments: &[ScalarValue],
        context: &FunctionContext<'_>,
    ) -> Result<ScalarValue, FunctionError> {
        if let Some(entry) = self.entry.general {
            self.invoke_general(entry, arguments, context)
        } else if let [left, right] = arguments {
            self.invoke_binary(left, right, context)
        } else {
            Err(FunctionError::InvalidProgram)
        }
    }

    fn invoke_general(
        &self,
        entry: ScalarHandler,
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
        crate::test_support::record(|counts| counts.invoke += 1);
        if !self.description.variadic_array {
            return entry(&FunctionCall { info: self, element: None, arguments, context });
        }
        self.invoke_variadic(entry, arguments, context)
    }

    /// Borrow separate arguments when the bound function supports it.
    /// Both operands must have been evaluated before checking strictness.
    #[inline(always)]
    pub fn invoke_binary(
        &self,
        left: &ScalarValue,
        right: &ScalarValue,
        context: &FunctionContext<'_>,
    ) -> Result<ScalarValue, FunctionError> {
        (self.entry.pair)(self, left, right, context)
    }

    fn invoke_general_pair(
        &self,
        left: &ScalarValue,
        right: &ScalarValue,
        context: &FunctionContext<'_>,
    ) -> Result<ScalarValue, FunctionError> {
        let entry = self.entry.general.ok_or(FunctionError::InvalidProgram)?;
        self.invoke_general(entry, &[left.clone(), right.clone()], context)
    }

    // The registry supplies the implementation at compile time. Both
    // ways of invoking a binary function share this strictness check.
    #[inline(always)]
    pub(crate) fn call_binary(
        &self,
        handler: BinaryHandler,
        left: &ScalarValue,
        right: &ScalarValue,
    ) -> Result<ScalarValue, FunctionError> {
        if (left.is_null() || right.is_null())
            && self.description.null_behavior == NullBehavior::Strict
        {
            return Ok(ScalarValue::NULL);
        }
        #[cfg(any(test, feature = "test-support"))]
        crate::test_support::record(|counts| counts.invoke += 1);
        handler(self, left, right)
    }

    fn invoke_variadic(
        &self,
        entry: ScalarHandler,
        arguments: &[ScalarValue],
        context: &FunctionContext<'_>,
    ) -> Result<ScalarValue, FunctionError> {
        let (array, fixed) = arguments.split_last().ok_or(FunctionError::InvalidProgram)?;
        let ty = self.description.argument_types[fixed.len()].base_type().oid();
        let element = ty.array_element().ok_or(FunctionError::InvalidProgram)?.sql_type();
        let mut expanded = fixed.to_vec();
        if array.is_null() {
            // format() treats a NULL array as zero supplied parameters.
            use sql_types::postgres::routines::{Implementation, SessionFunction};
            if matches!(self.implementation, Implementation::Session(SessionFunction::HashPartition { .. })) {
                return Ok(ScalarValue::boolean(false));
            }
            if self.implementation != Implementation::Session(SessionFunction::Format) {
                return Ok(ScalarValue::NULL);
            }
        } else {
            let bytes = array.as_bytes()?.ok_or(FunctionError::TypeMismatch)?;
            let literal = charset::decode_utf8(bytes).map_err(|_| FunctionError::InvalidText)?;
            let items = sql_types::postgres::Array::parse(literal, ty).ok_or(FunctionError::InvalidText)?;
            expanded.reserve(items.elements.len());
            for (index, item) in items.elements.into_iter().enumerate() {
                if index.is_multiple_of(64) { context.control.check()?; }
                expanded.push(match item {
                    Some(value) => crate::builtins::cast::input_value(Some(context), value, &element)?,
                    None => ScalarValue::NULL,
                });
            }
        }
        entry(&FunctionCall { info: self, element: Some(&element), arguments: &expanded, context })
    }
}

impl<'call> FunctionCall<'call> {
    pub fn context(&self) -> &'call FunctionContext<'call> {
        self.context
    }

    #[inline]
    pub fn arguments(&self) -> &'call [ScalarValue] {
        self.arguments
    }

    pub fn value(&self, index: usize) -> Result<&'call ScalarValue, FunctionError> {
        self.arguments
            .get(index)
            .ok_or(FunctionError::InvalidProgram)
    }

    pub fn argument_type(&self, index: usize) -> Result<&'call SqlType, FunctionError> {
        if let Some(element) = self.element {
            if index >= self.info.description.argument_types.len() - 1 && index < self.arguments.len() {
                return Ok(element);
            }
        }
        self.info
            .description
            .argument_types
            .get(index)
            .ok_or(FunctionError::InvalidProgram)
    }

    pub fn view(&self, index: usize) -> Result<ScalarValueView<'call>, FunctionError> {
        Ok(self.value(index)?.view(self.argument_type(index)?)?)
    }

    pub fn text(&self, index: usize) -> Result<Cow<'call, str>, FunctionError> {
        let ScalarValueView::Text {
            bytes, collation, ..
        } = self.view(index)?
        else {
            return Err(FunctionError::TypeMismatch);
        };
        decode_text(bytes, collation)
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

    #[inline]
    pub fn return_type(&self) -> &'call SqlType {
        &self.info.description.return_type
    }

    pub fn input_collation(&self) -> Option<Oid> {
        self.info.description.input_collation
    }

    pub fn text_result(&self, text: &str) -> Result<ScalarValue, FunctionError> {
        encode_text(self.return_type(), text)
    }
}

fn encoding_error(error: EncodingError) -> FunctionError {
    match error {
        EncodingError::Capacity => FunctionError::StringTooLong,
        _ => FunctionError::InvalidText,
    }
}

pub(crate) fn decode_text(
    bytes: &[u8],
    collation: TextCollation,
) -> Result<Cow<'_, str>, FunctionError> {
    collation.charset().decode(bytes).map_err(encoding_error)
}

pub(crate) fn encode_text(result: &SqlType, text: &str) -> Result<ScalarValue, FunctionError> {
    let collation = result.text_collation().ok_or(FunctionError::TypeMismatch)?;
    let bytes = collation.charset().encode(text).map_err(encoding_error)?;
    if bytes.len() > i32::MAX as usize {
        return Err(FunctionError::StringTooLong);
    }
    Ok(ScalarValue::from_bytes(result, &bytes)?)
}
