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

//! Array, range and record constructors and accessors.

use super::*;
use crate::{json_subscript, postgres, subscript};
use sql_function::FunctionInfo;
use sql_types::{postgres::ArraySubscripts, Oid};

impl<'a> ColumnEvaluation<'a> {
    pub(super) fn construct(
        &self,
        result: &SqlType,
        rows: &RowSet,
        inputs: &'a [Arc<PhysicalExpr>],
        build: impl Fn(Vec<ScalarValue>, EvalContext<'_>) -> Result<ScalarValue, Error>,
    ) -> Result<Vector, Error> {
        let frame = self.arguments(inputs, rows)?;
        self.collect(result, rows, |position| {
            build(frame.read(self, inputs, position)?, self.at(position))
        })
    }

    pub(super) fn array(
        &self,
        result: &SqlType,
        rows: &RowSet,
        inputs: &'a [Arc<PhysicalExpr>],
        element: Oid,
    ) -> Result<Vector, Error> {
        self.collect(result, rows, |position| {
            // Validate each child before evaluating the next. An invalid
            // array shape must stop later calls with observable effects.
            let selected = RowSet::Range(position..position + 1);
            let values = inputs.iter().map(|expr| {
                self.operand(expr, &selected)
                    .and_then(|column| Ok(column.read(expr.result_type(), position)?))
                    .map_err(|error| {
                        if element.is_true_array() {
                            return error;
                        }
                        let base = expr.result_type().base_type();
                        if matches!(error, Error::StringTooLong | Error::ValueTooLong) {
                            if let Some(width) = base.max_chars() {
                                return Error::Function(Box::new(sql_error::Diagnostic::error(
                                    sql_error::SqlState::STRING_DATA_RIGHT_TRUNCATION,
                                    format!(
                                        "value too long for type {}({width})",
                                        base.oid().display_name()
                                    ),
                                )));
                            }
                        }
                        error
                    })
            });
            array_value(
                values,
                inputs.iter().map(|expr| expr.result_type()),
                element,
                result,
            )
        })
    }

    pub(super) fn subscript(
        &self,
        result: &SqlType,
        rows: &RowSet,
        array: &'a PhysicalExpr,
        bounds: &'a [Arc<PhysicalExpr>],
        spec: &ArraySubscripts,
    ) -> Result<Vector, Error> {
        let length = self.length();
        let values = self.operand(array, rows)?;
        let mut pending = rows.filter(length, &self.cache, |position| {
            Ok::<_, Error>(!values.is_null(position)?)
        })?;
        if pending.len(length) == 0 {
            return Ok(Vector::Constant(ScalarValue::NULL));
        }
        let declaration = array.result_type().base_type();
        if declaration.oid() == Oid::JSONB {
            let [key] = bounds else {
                return Err(Error::InvalidProgram);
            };
            let keys = self.operand(key, &pending)?;
            return self.collect(result, &pending, |position| {
                json_subscript::read(
                    &values.read(array.result_type(), position)?,
                    &keys.read(key.result_type(), position)?,
                )
            });
        }
        let mut indices = Vec::with_capacity(bounds.len());
        for bound in bounds {
            let column = self.operand(bound, &pending)?;
            pending = pending.filter(length, &self.cache, |position| {
                Ok::<_, Error>(!column.is_null(position)?)
            })?;
            if pending.len(length) == 0 {
                return Ok(Vector::Constant(ScalarValue::NULL));
            }
            indices.push((column, bound.result_type()));
        }
        let storage = if declaration.record_element().is_some() {
            result
                .base_type()
                .builtin()
                .and_then(Oid::array_type)
                .unwrap_or(Oid::TEXT_ARRAY)
        } else {
            declaration.oid()
        };
        let mut keys = Vec::with_capacity(indices.len());
        self.collect(result, &pending, |position| {
            keys.clear();
            for (index, ty) in &indices {
                keys.push(
                    index
                        .read(ty, position)?
                        .as_i64()?
                        .ok_or(Error::InvalidRow)?,
                );
            }
            subscript::read(
                &values.read(array.result_type(), position)?,
                storage,
                spec,
                &keys,
            )
        })
    }

    pub(super) fn array_compare(
        &self,
        result_type: &SqlType,
        rows: &RowSet,
        input: &'a PhysicalExpr,
        array: &'a PhysicalExpr,
        function: &FunctionInfo,
        all: bool,
    ) -> Result<Vector, Error> {
        let values = self.operand(input, rows)?;
        let arrays = self.operand(array, rows)?;
        self.collect(result_type, rows, |position| {
            let active = RowSet::Range(position..position + 1);
            let context = self.at(position);
            let [left, right] = function.argument_types() else {
                return Err(Error::InvalidProgram);
            };
            let enum_type = array.result_type().enum_element().map(SqlType::base_type);
            let element_type = array.result_type().array_storage_element();
            let record = element_type.is_none() && array.result_type().record_element().is_some();
            let array = arrays.read(array.result_type(), position)?;
            let Some(bytes) = array.as_bytes()? else {
                return Ok(ScalarValue::NULL);
            };
            let literal = std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
            let array = sql_types::postgres::Array::parse(literal, Oid::TEXT_ARRAY)
                .ok_or(Error::InvalidText)?;
            let mut result = Truth::from(all);
            for (index, element) in array.elements.into_iter().enumerate() {
                context.check_iteration(index)?;
                let member = Vector::Constant(match (enum_type, element) {
                    (_, None) => ScalarValue::NULL,
                    (None, Some(text)) if record => postgres::text(text),
                    (None, Some(text)) => match element_type.ok_or(Error::InvalidProgram)? {
                        Oid::TEXT => postgres::text(text),
                        ty => postgres::array_element(&text, ty)?,
                    },
                    (Some(ty), Some(id)) => ScalarValue::named_enum(
                        ty,
                        Oid(id.parse().map_err(|_| Error::InvalidText)?),
                    )?,
                });
                let matched = self
                    .invoke(
                        result_type,
                        &active,
                        &[(&values, left), (&member, right)],
                        function,
                    )?
                    .read(result_type, position)?
                    .truth()?;
                if matched == Truth::Unknown {
                    result = Truth::Unknown;
                } else if matched != Truth::from(all) {
                    return Ok(matched.into());
                }
            }
            Ok(result.into())
        })
    }
}

fn array_value<'a>(
    inputs: impl ExactSizeIterator<Item = Result<ScalarValue, Error>>,
    types: impl Iterator<Item = &'a SqlType>,
    element: Oid,
    result: &SqlType,
) -> Result<ScalarValue, Error> {
    if element.is_true_array() {
        use sql_types::postgres::{Array, ArrayDimension};
        let mut elements = Vec::new();
        let mut dimensions = Vec::new();
        let count = inputs.len();
        for (i, value) in inputs.enumerate() {
            let value = value?;
            let bytes = value.as_bytes()?.ok_or(Error::InvalidText)?;
            let part = Array::parse(
                std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?,
                element,
            )
            .ok_or(Error::InvalidText)?;
            if i == 0 {
                dimensions = part.dimensions;
            } else if dimensions != part.dimensions {
                return Err(Error::Function(Box::new(sql_error::Diagnostic::error(
                    sql_error::SqlState::ARRAY_SUBSCRIPT_ERROR,
                    "multidimensional arrays must have array expressions with matching dimensions",
                ))));
            }
            elements.extend(part.elements);
        }
        if dimensions.len() >= Array::MAX_DIMENSIONS {
            return Err(Error::ProgramLimit);
        }
        if !elements.is_empty() {
            dimensions.insert(
                0,
                ArrayDimension {
                    lower: 1,
                    len: count as i32,
                },
            );
        }
        return Ok(postgres::text(
            Array {
                dimensions,
                elements,
            }
            .to_string(),
        ));
    }
    let elements = inputs
        .map(|value| {
            let value = value?;
            if value.is_null() {
                return Ok(None);
            }
            if element == Oid::ANYENUM {
                // Enum arrays carry stable member OIDs through storage and comparison.
                return Ok(Some(
                    value
                        .enum_member()
                        .ok_or(Error::TypeMismatch)?
                        .0
                        .to_string(),
                ));
            }
            postgres::array_item_text(&value, element).map(Some)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let target = result.oid();
    if matches!(target, Oid::INT2_VECTOR | Oid::OID_VECTOR) {
        if elements.is_empty() || elements.iter().any(Option::is_none) {
            return Err(Error::Function(Box::new(sql_error::Diagnostic::error(
                sql_error::SqlState::DATATYPE_MISMATCH,
                format!("array is not a valid {}", target.name()),
            ))));
        }
        return Ok(postgres::text(
            elements.into_iter().flatten().collect::<Vec<_>>().join(" "),
        ));
    }
    let text = sql_types::postgres::Array::vector(1, elements).to_string();
    if target == Oid::RECORD_ARRAY {
        let layouts = types.cloned().collect();
        return Ok(ScalarValue::record_array(text.into_bytes().into(), layouts));
    }
    Ok(postgres::text(text))
}
