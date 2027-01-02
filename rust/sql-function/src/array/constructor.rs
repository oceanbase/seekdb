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

//! Encode each value before the next operand is evaluated.
use super::{text, Error};
use sql_types::{
    postgres::{Array, ArrayDimension},
    Oid, SqlType,
};
use values::ScalarValue;

pub struct Constructor {
    element: Oid,
    target: Oid,
    inputs: Box<[SqlType]>,
}

impl Constructor {
    pub fn new(element: Oid, target: Oid, inputs: Box<[SqlType]>) -> Self {
        Self {
            element,
            target,
            inputs,
        }
    }

    pub fn retained_bytes(&self) -> usize {
        size_of::<Self>() + size_of_val(self.inputs.as_ref())
    }
}

pub struct PartialArray<'a> {
    plan: &'a Constructor,
    next: usize,
    dimensions: Vec<ArrayDimension>,
    elements: Vec<Option<String>>,
}

impl<'a> PartialArray<'a> {
    pub fn new(plan: &'a Constructor) -> Self {
        Self {
            plan,
            next: 0,
            dimensions: Vec::new(),
            elements: Vec::with_capacity(plan.inputs.len()),
        }
    }

    /// Give truncation the element's declared type, even in a nested array.
    pub fn truncation(&self) -> Option<Box<sql_error::Diagnostic>> {
        if self.plan.element.is_true_array() {
            return None;
        }
        let base = self.plan.inputs.get(self.next)?.base_type();
        let width = base.max_chars()?;
        Some(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::STRING_DATA_RIGHT_TRUNCATION,
            format!(
                "value too long for type {}({width})",
                base.oid().display_name()
            ),
        )))
    }

    pub fn push(&mut self, value: &ScalarValue) -> Result<(), Error> {
        let element = self.plan.element;
        if element.is_true_array() {
            let bytes = value.as_bytes()?.ok_or(Error::InvalidText)?;
            let part = super::parse(bytes, element)?;
            if self.next == 0 {
                self.dimensions = part.dimensions;
            } else if self.dimensions != part.dimensions {
                return Err(Error::Function(Box::new(sql_error::Diagnostic::error(
                    sql_error::SqlState::ARRAY_SUBSCRIPT_ERROR,
                    "multidimensional arrays must have array expressions with matching dimensions",
                ))));
            }
            self.elements.extend(part.elements);
        } else {
            self.elements.push(if value.is_null() {
                None
            } else if element == Oid::ANYENUM {
                Some(
                    value
                        .enum_member()
                        .ok_or(Error::TypeMismatch)?
                        .0
                        .to_string(),
                )
            } else {
                Some(super::storage_text(value, element)?)
            });
        }
        self.next += 1;
        Ok(())
    }

    pub fn finish(self) -> Result<ScalarValue, Error> {
        let Self {
            plan,
            mut dimensions,
            elements,
            ..
        } = self;
        if plan.element.is_true_array() {
            if dimensions.len() >= Array::MAX_DIMENSIONS {
                return Err(Error::ProgramLimit);
            }
            if !elements.is_empty() {
                dimensions.insert(
                    0,
                    ArrayDimension {
                        lower: 1,
                        len: plan.inputs.len() as i32,
                    },
                );
            }
            return Ok(text(
                Array {
                    dimensions,
                    elements,
                }
                .to_string(),
            ));
        }
        if matches!(plan.target, Oid::INT2_VECTOR | Oid::OID_VECTOR) {
            if elements.is_empty() || elements.iter().any(Option::is_none) {
                return Err(Error::Function(Box::new(sql_error::Diagnostic::error(
                    sql_error::SqlState::DATATYPE_MISMATCH,
                    format!("array is not a valid {}", plan.target.name()),
                ))));
            }
            return Ok(text(
                elements.into_iter().flatten().collect::<Vec<_>>().join(" "),
            ));
        }
        let literal = Array::vector(1, elements).to_string();
        if plan.target == Oid::RECORD_ARRAY {
            return Ok(ScalarValue::record_array(
                literal.into_bytes().into(),
                plan.inputs.to_vec(),
            ));
        }
        Ok(text(literal))
    }
}
