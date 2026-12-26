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
    diagnostic, postgres, record, Error, EvalContext, FunctionAssertion, FunctionNotice,
    PhysicalExpr, ScalarValue,
};
use sql_types::{postgres::routines::SessionFunction, FractionalSecondsPrecision, Oid, SqlType};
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
    Like {
        cache: sql_function::LikeMatcher,
        insensitive: bool,
    },
    ArrayComparison {
        ty: SqlType,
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
        domain: Option<Oid>,
    },
    Record {
        types: Box<[SqlType]>,
    },
    ArrayAccess {
        element: Option<SqlType>,
        ty: Oid,
        membership: bool,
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
            Self::Like { cache, insensitive } => {
                Ok(cache.evaluate(&values[0], &values[1], &values[2], *insensitive)?)
            }
            Self::ArrayComparison { ty, function, all } => {
                let input = &values[0];
                let enum_type = ty.enum_element();
                let record = ty.record_element().is_some();
                let element_type = ty.base_type().oid().array_element();
                let array = &values[1];
                let Some(bytes) = array.as_bytes()? else {
                    return Ok(ScalarValue::NULL);
                };
                let literal = std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
                let array = sql_types::postgres::Array::parse(literal, Oid::TEXT_ARRAY)
                    .ok_or(Error::InvalidText)?;
                let mut result = Truth::from(*all);
                for (index, element) in array.elements.into_iter().enumerate() {
                    context.check_iteration(index)?;
                    let element = match (enum_type, element) {
                        (_, None) => ScalarValue::NULL,
                        (None, Some(text)) if record => postgres::text(text),
                        (None, Some(text)) => match element_type.ok_or(Error::InvalidProgram)? {
                            Oid::TEXT => postgres::text(text),
                            ty => postgres::input(text, ty, -1)?,
                        },
                        (Some(ty), Some(id)) => ScalarValue::named_enum(
                            ty,
                            Oid(id.parse().map_err(|_| Error::InvalidText)?),
                        )?,
                    };
                    let matched = function
                        .invoke_binary(input, &element, &context.functions)?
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
                        let Some(site) = context.functions.services.pl_return_context(*function)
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
            Self::Timestamp { utc, precision } => {
                let timestamp = context.statement_timestamp.ok_or(Error::MissingInput)?;
                let offset = if *utc {
                    0
                } else {
                    context
                        .functions
                        .services
                        .time_zone()
                        .map(|zone| zone.offset_at_utc(timestamp.div_euclid(1_000_000)))
                        .transpose()?
                        .unwrap_or(0)
                };
                let micros = timestamp
                    .checked_add(i64::from(offset) * 1_000_000)
                    .ok_or(Error::TemporalFieldOverflow)?;
                sql_types::postgres::timestamp::from_unix(micros)
                    .and_then(|n| {
                        sql_types::postgres::timestamp::round(n, i32::from(precision.digits()))
                    })
                    .map(ScalarValue::bigint)
                    .ok_or(Error::TemporalFieldOverflow)
            }
            Self::Field { slot, ty } => record::field(
                std::mem::replace(&mut values[0], ScalarValue::NULL),
                *slot,
                ty.clone(),
            ),
            Self::Record { types } => record::construct_slice(values, types),
            Self::RecordNull { negated, row_width } => Ok(Truth::from(record::null_test(
                values[0].as_bytes()?,
                *negated,
                *row_width,
            )?)
            .into()),
            Self::Range { domain } => {
                let (lo, hi, bounds) = match &*values {
                    [] => return Ok(postgres::text("empty".into())),
                    [lo, hi] => (lo, hi, &b"[)"[..]),
                    [lo, hi, flags] => (lo, hi, flags.as_bytes()?.ok_or(Error::InvalidText)?),
                    _ => return Err(Error::InvalidText),
                };
                // Query execution can check a domain before constructing even an
                // empty range. Standalone row programs use the relation's checks.
                if let Some(domain) = *domain {
                    let function =
                        sql_types::postgres::routines::SessionFunction::DomainInput(domain, None);
                    for value in [lo, hi] {
                        context
                            .functions
                            .services
                            .session_value(function, std::slice::from_ref(value))
                            .transpose()?;
                    }
                }
                let text =
                    sql_types::postgres::make_integer_range(lo.as_i64()?, hi.as_i64()?, bounds)
                        .map_err(|message| {
                            Error::Function(Box::new(sql_error::Diagnostic::error(
                                sql_error::SqlState::INVALID_PARAMETER_VALUE,
                                message,
                            )))
                        })?;
                Ok(postgres::text(text))
            }
            Self::ArrayAccess {
                element,
                ty,
                membership,
                cache,
            } => {
                let value = &values[0];
                let item = &values[1];
                if let Some(element) = element {
                    let (Some(raw), Some(n)) = (value.as_bytes()?, item.as_i64()?) else {
                        return Ok(ScalarValue::NULL);
                    };
                    let literal = std::str::from_utf8(raw).map_err(|_| Error::InvalidText)?;
                    let parsed = sql_types::postgres::Array::parse(literal, Oid::TEXT_ARRAY)
                        .ok_or(Error::InvalidText)?;
                    if parsed.dimensions.len() != 1 {
                        return Ok(ScalarValue::NULL);
                    }
                    let Some(id) = n
                        .checked_sub(i64::from(parsed.lower()))
                        .and_then(|offset| usize::try_from(offset).ok())
                        .and_then(|i| parsed.elements.get(i))
                        .and_then(Option::as_ref)
                    else {
                        return Ok(ScalarValue::NULL);
                    };
                    return Ok(ScalarValue::named_enum(
                        element,
                        Oid(id.parse().map_err(|_| Error::InvalidText)?),
                    )?);
                }
                match cache {
                    Some(slot) => context
                        .state
                        .array_membership
                        .lookup(*slot, *ty, value, item),
                    None => postgres::array_access(*ty, value, item, *membership),
                }
            }
        }
    }
}
