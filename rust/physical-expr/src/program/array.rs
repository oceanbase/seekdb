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

//! Evaluate and convert each array element before entering the next one.
//! A nested constructor cannot overwrite its parent's partial result.

use crate::{postgres, Error, ScalarValue};
use sql_types::{
    postgres::{Array, ArrayDimension},
    Oid, SqlType,
};

pub(super) struct Constructor {
    pub(super) element: Oid,
    pub(super) target: Oid,
    pub(super) inputs: Box<[SqlType]>,
}

pub(super) struct PartialArray<'a> {
    plan: &'a Constructor,
    next: usize,
    dimensions: Vec<ArrayDimension>,
    elements: Vec<Option<String>>,
}

impl<'a> PartialArray<'a> {
    pub(super) fn new(plan: &'a Constructor) -> Self {
        Self {
            plan,
            next: 0,
            dimensions: Vec::new(),
            elements: Vec::with_capacity(plan.inputs.len()),
        }
    }

    pub(super) fn element_error(&self, error: Error) -> Error {
        if !self.plan.element.is_true_array()
            && matches!(error, Error::StringTooLong | Error::ValueTooLong)
        {
            if let Some(input) = self.plan.inputs.get(self.next) {
                let base = input.base_type();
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
        }
        error
    }

    pub(super) fn push(&mut self, value: &ScalarValue) -> Result<(), Error> {
        let element = self.plan.element;
        if element.is_true_array() {
            let bytes = value.as_bytes()?.ok_or(Error::InvalidText)?;
            let part = Array::parse(
                std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?,
                element,
            )
            .ok_or(Error::InvalidText)?;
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
            let stored = match element {
                Oid::REGTYPE | Oid::REGCLASS => Oid::OID,
                ty => ty,
            };
            self.elements.push(
                (!value.is_null())
                    .then(|| postgres::type_output(value, stored))
                    .transpose()?,
            );
        }
        self.next += 1;
        Ok(())
    }

    pub(super) fn finish(self) -> Result<ScalarValue, Error> {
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
            return Ok(postgres::text(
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
            return Ok(postgres::text(
                elements.into_iter().flatten().collect::<Vec<_>>().join(" "),
            ));
        }
        let text = Array::vector(1, elements).to_string();
        if plan.target == Oid::RECORD_ARRAY {
            return Ok(ScalarValue::record_array(
                text.into_bytes().into(),
                plan.inputs.to_vec(),
            ));
        }
        Ok(postgres::text(text))
    }
}
