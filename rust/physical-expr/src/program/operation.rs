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

//! Bound operations over an already evaluated argument range. SQL function
//! bodies have their own programs, input numbering and projection scopes.

use crate::{
    diagnostic, record, Error, EvalContext, FunctionAssertion, FunctionNotice,
    PhysicalExpr, ScalarValue,
};
use sql_types::{postgres::routines::SessionFunction, FractionalSecondsPrecision, Oid, SqlType};
use sql_function::array::ArrayReader;
use std::sync::Arc;
use values::Truth;

pub(crate) struct SessionCall {
    pub(super) function: SessionFunction,
    pub(super) result: SqlType,
}

impl SessionCall {
    #[inline]
    pub(super) fn invoke(
        &self,
        values: &[ScalarValue],
        context: &EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        if self.function.strict() && values.iter().any(ScalarValue::is_null) {
            return Ok(ScalarValue::NULL);
        }
        Ok(context.functions.services.call_typed(self.function, values, &self.result)?)
    }
}

pub(super) enum Operation {
    Attribute {
        number: i16,
        actual: Option<Oid>,
        expected: Oid,
    },
    ArrayComparison {
        reader: ArrayReader,
        function: Arc<sql_function::FunctionInfo>,
        all: bool,
    },
    Sql {
        body: Arc<PhysicalExpr>,
        strict: bool,
        assertions: Box<[FunctionAssertion]>,
        notices: Box<[FunctionNotice]>,
        function: Oid,
        procedural: bool,
    },
    Session(SessionCall),
    Timestamp {
        utc: bool,
        precision: FractionalSecondsPrecision,
    },
    Field {
        slot: usize,
        ty: SqlType,
    },
    Range {
        subtype: Option<Oid>,
    },
    Record {
        types: Box<[SqlType]>,
    },
    Subscript(crate::subscript::Subscript),
    ArrayElement(ArrayReader),
    ArrayMember {
        ty: Oid,
        cache: Option<usize>,
    },
    RecordNull {
        negated: bool,
        row_width: Option<usize>,
    },
}

impl Operation {
    pub(super) fn retained_bytes(&self) -> usize {
        size_of::<Self>()
            + match self {
                Self::Sql {
                    assertions,
                    notices,
                    ..
                } => size_of_val(assertions.as_ref()) + size_of_val(notices.as_ref()),
                Self::Record { types } => size_of_val(types.as_ref()),
                Self::ArrayComparison { function, .. } => function.retained_bytes(),
                _ => 0,
            }
    }

    pub(super) fn apply(
        &self,
        values: &mut [ScalarValue],
        context: &EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        match self {
            Self::Attribute {
                number,
                actual,
                expected,
            } => {
                use sql_error::{Diagnostic, SqlState};
                let diagnostic = if let Some(actual) = actual {
                    let mut report = Diagnostic::error(
                        SqlState::DATATYPE_MISMATCH,
                        format!("attribute {number} of type record has wrong type"),
                    );
                    report.detail = Some(format!(
                        "Table has type {}, but query expects {}.",
                        actual.display_name(),
                        expected.display_name()
                    ));
                    report
                } else {
                    Diagnostic::error(
                        SqlState::UNDEFINED_COLUMN,
                        format!("attribute {number} of type record has been dropped"),
                    )
                };
                Err(Error::Function(Box::new(diagnostic)))
            }
            Self::ArrayComparison { reader, function, all } => {
                let Some(elements) = reader.elements(&values[1])? else {
                    return Ok(ScalarValue::NULL);
                };
                let mut result = Truth::from(*all);
                for (index, element) in elements.enumerate() {
                    context.check_iteration(index)?;
                    let matched = function
                        .invoke(&[values[0].clone(), element?], &context.functions)?
                        .truth()?;
                    if matched == Truth::Unknown {
                        result = Truth::Unknown;
                    } else if matched != Truth::from(*all) {
                        return Ok(matched.into());
                    }
                }
                Ok(result.into())
            }
            Self::Sql {
                body,
                strict,
                assertions,
                notices,
                function,
                procedural,
            } => {
                let inputs = &*values;
                if *strict && inputs.iter().any(|v| v.is_null()) {
                    return Ok(ScalarValue::NULL);
                }
                for check in assertions {
                    check.check(inputs, *context)?;
                }
                if let Some(emit) = context.notice {
                    for notice in notices {
                        emit(notice.render(inputs, Some(context.functions))?);
                    }
                }
                body.evaluate_with_context(inputs, *context)
                    .map_err(|error| {
                        if !*procedural || matches!(error, Error::Interrupted(_)) {
                            return error;
                        }
                        let Some(site) = context.functions.services.projection_context(*function)
                        else {
                            return error;
                        };
                        let mut report = diagnostic::diagnostic(error);
                        report.context = Some(match report.context {
                            Some(inner) => format!("{inner}\n{site}"),
                            None => site,
                        });
                        Error::Function(Box::new(report))
                    })
            }
            Self::Session(call) => call.invoke(values, context),
            Self::Timestamp { utc, precision } => Ok(sql_function::statement_timestamp(
                context.functions.services,
                context.statement_timestamp.ok_or(Error::MissingInput)?,
                *utc,
                *precision,
            )?),
            Self::Field { slot, ty } => record::field(
                std::mem::replace(&mut values[0], ScalarValue::NULL),
                *slot,
                ty.clone(),
            ),
            Self::Record { types } => Ok(sql_function::record::construct(values, types)?),
            Self::RecordNull { negated, row_width } => Ok(Truth::from(record::null_test(
                values[0].as_bytes()?,
                *negated,
                *row_width,
            )?)
            .into()),
            Self::Range { subtype } => Ok(sql_function::integer_range(
                context.functions.services, *subtype, values,
            )?),
            Self::Subscript(access) => access.read(&values[0], &values[1..]),
            Self::ArrayElement(reader) => Ok(reader.get(&values[0], &values[1])?),
            Self::ArrayMember { ty, cache } => match cache {
                Some(slot) => Ok(context.state.array_membership.lookup(*slot, *ty, &values[0], &values[1])?),
                None => Ok(sql_function::array::array_contains(*ty, &values[0], &values[1])?),
            },
        }
    }
}
