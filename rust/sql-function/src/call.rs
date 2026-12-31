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

use crate::{FunctionContext, FunctionError, FunctionInfo, FunctionInput};
use charset::{EncodingError, TextCollation};
use column_batch::{BatchError, ColumnWriter, VectorRef};
use sql_types::{
    postgres::routines::{Implementation, SessionFunction},
    Oid, SqlType,
};
use std::{borrow::Cow, cell::OnceCell};
use values::{ScalarValue, ScalarValueView};

type ValueSlot = OnceCell<Result<ScalarValue, values::Error>>;

/// A row of already evaluated columns. Only consumers of the complete scalar
/// need to decode its storage width or record descriptor. Such decodes are
/// shared by aliases of the same source, mapping and SQL declaration.
enum Arguments<'call> {
    Columns {
        columns: &'call [VectorRef<'call>],
        row: usize,
        sources: &'call [Option<usize>],
        slots: &'call [ValueSlot],
    },
    Decoded(&'call [ScalarValue]),
}

pub(crate) struct FunctionCall<'call> {
    pub(crate) info: &'call FunctionInfo,
    element: Option<&'call SqlType>,
    arguments: Arguments<'call>,
    context: &'call FunctionContext<'call>,
}

/// Catalog adapters pass a value operation only for this invocation. The
/// bound function stores the batch entry point and no scalar alternative.
pub(crate) fn apply_rows(
    info: &FunctionInfo,
    context: &FunctionContext<'_>,
    input: FunctionInput<'_>,
    output: &mut ColumnWriter<'_>,
    body: fn(&FunctionCall<'_>) -> Result<ScalarValue, FunctionError>,
) -> Result<(), FunctionError> {
    // Session services take a complete parameter slice, and a VARIADIC
    // array must be expanded before the body can inspect its arguments.
    if !info.description.variadic_array
        && !matches!(info.implementation, Implementation::Session(_))
    {
        let sources = input.argument_sources(context.control)?;
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(sources.len())
            .map_err(|_| BatchError::MemoryLimit)?;
        return input.map_rows(context.control, output, |row, position| {
            slots.resize_with(sources.len(), ValueSlot::new);
            let context = &FunctionContext {
                batch_row: Some((position, input.cache())),
                ..*context
            };
            let result = body(&FunctionCall {
                info,
                element: None,
                arguments: Arguments::Columns {
                    columns: input.arguments(),
                    row,
                    sources: &sources,
                    slots: &slots,
                },
                context,
            });
            slots.clear();
            result
        });
    }

    input.for_each_row(context.control, output, |position, arguments| {
        let context = &FunctionContext {
            batch_row: Some((position, input.cache())),
            ..*context
        };
        if !info.description.variadic_array {
            return body(&FunctionCall {
                info,
                element: None,
                arguments: Arguments::Decoded(arguments),
                context,
            });
        }
        let (array, fixed) = arguments
            .split_last()
            .ok_or(FunctionError::InvalidProgram)?;
        let ty = info.description.argument_types[fixed.len()]
            .base_type()
            .oid();
        let element = ty
            .array_element()
            .ok_or(FunctionError::InvalidProgram)?
            .sql_type();
        let mut expanded = fixed.to_vec();
        if array.is_null() {
            // format() treats a NULL array as zero supplied parameters.
            if matches!(
                info.implementation,
                Implementation::Session(SessionFunction::HashPartition { .. })
            ) {
                return Ok(ScalarValue::boolean(false));
            }
            if info.implementation != Implementation::Session(SessionFunction::Format) {
                return Ok(ScalarValue::NULL);
            }
        } else {
            let bytes = array.as_bytes()?.ok_or(FunctionError::TypeMismatch)?;
            let literal = charset::decode_utf8(bytes).map_err(|_| FunctionError::InvalidText)?;
            let items =
                sql_types::postgres::Array::parse(literal, ty).ok_or(FunctionError::InvalidText)?;
            expanded.reserve(items.elements.len());
            for (index, item) in items.elements.into_iter().enumerate() {
                if index.is_multiple_of(64) {
                    context.control.check()?;
                }
                expanded.push(match item {
                    Some(value) => {
                        crate::builtins::cast::input_value(Some(context), value, &element)?
                    }
                    None => ScalarValue::NULL,
                });
            }
        }
        body(&FunctionCall {
            info,
            element: Some(&element),
            arguments: Arguments::Decoded(&expanded),
            context,
        })
    })
}

impl<'call> FunctionCall<'call> {
    pub fn context(&self) -> &'call FunctionContext<'call> {
        self.context
    }

    /// Enumerating an argument list requests complete values. Checking its
    /// arity does not fetch any slot.
    pub fn arguments(
        &self,
    ) -> impl ExactSizeIterator<Item = Result<&'call ScalarValue, FunctionError>> + '_ {
        (0..self.argument_count()).map(|index| self.value(index))
    }

    pub fn argument_count(&self) -> usize {
        match self.arguments {
            Arguments::Columns { columns, .. } => columns.len(),
            Arguments::Decoded(values) => values.len(),
        }
    }

    pub fn session_arguments(&self) -> Result<&'call [ScalarValue], FunctionError> {
        match self.arguments {
            Arguments::Decoded(values) => Ok(values),
            Arguments::Columns { .. } => Err(FunctionError::InvalidProgram),
        }
    }

    pub fn value(&self, index: usize) -> Result<&'call ScalarValue, FunctionError> {
        match self.arguments {
            Arguments::Decoded(values) => values.get(index).ok_or(FunctionError::InvalidProgram),
            Arguments::Columns {
                columns,
                row,
                sources,
                slots,
            } => {
                let source = sources
                    .get(index)
                    .ok_or(FunctionError::InvalidProgram)?
                    .unwrap_or(index);
                let column = columns[source];
                if let Some(value) = column.constant() {
                    return Ok(value);
                }
                Ok(slots[source]
                    .get_or_init(|| column.read(row))
                    .as_ref()
                    .map_err(|&error| error)?)
            }
        }
    }

    pub fn argument_type(&self, index: usize) -> Result<&'call SqlType, FunctionError> {
        if let Some(element) = self.element {
            if index >= self.info.description.argument_types.len() - 1
                && index < self.argument_count()
            {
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
        let declaration = self.argument_type(index)?.base_type();
        if let Arguments::Columns { columns, row, .. } = self.arguments {
            let column = columns[index];
            // Only plain byte strings have no descriptor needed by a content
            // operation. Preserve the full scalar for metadata-sensitive reads.
            if column.constant().is_none()
                && column_batch::has_raw_bytes(declaration)
                && declaration == column.sql_type().base_type()
            {
                return Ok(match column.bytes(row)? {
                    Some(bytes) => ScalarValueView::try_bytes(declaration, bytes)?,
                    None => ScalarValueView::Null(declaration),
                });
            }
        }
        Ok(self.value(index)?.view(declaration)?)
    }

    pub fn bytes(&self, index: usize) -> Result<&'call [u8], FunctionError> {
        self.view(index)?
            .as_bytes()?
            .ok_or(FunctionError::TypeMismatch)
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
        match self.arguments {
            Arguments::Columns { columns, row, .. } => Ok(columns
                .get(index)
                .ok_or(FunctionError::InvalidProgram)?
                .is_null(row)?),
            Arguments::Decoded(_) => Ok(self.value(index)?.is_null()),
        }
    }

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
