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

use super::{text, Datum, Execution, Frame, Host, Oid, Program, Resolver, Trigger};
use sql_error::{Diagnostic, SqlState};
use sql_types::{postgres::Array, SqlType};
use values::ScalarValue;

pub(super) struct Image {
    pub table_oid: Datum,
    pub assigned: bool,
}

fn image(
    resolver: Resolver<'_>,
    ty: Oid,
    layout: &[Option<(String, SqlType)>],
    row: Option<&[ScalarValue]>,
) -> error::Result<Datum> {
    let Some(row) = row else {
        return Ok(Datum::Null);
    };
    let mut values = row.iter();
    let mut fields = Vec::with_capacity(layout.len());
    for entry in layout {
        fields.push(if let Some((_, field)) = entry {
            let value = values.next().ok_or_else(sql_error::invalid_row)?;
            Datum::read(resolver, field.clone(), value.clone())?
        } else {
            Datum::Null
        });
    }
    Ok(Datum::Named(ty, fields, layout.to_vec()))
}

fn returned_row(
    resolver: Resolver<'_>,
    call: &Trigger<'_>,
    value: Datum,
) -> error::Result<Option<Vec<ScalarValue>>> {
    let Some(original) = call.new.as_ref().or(call.old.as_ref()) else {
        return Ok(None);
    };
    if matches!(value, Datum::Null) {
        return Ok(None);
    }
    let mismatch = || {
        Diagnostic::error(
            SqlState::DATATYPE_MISMATCH,
            "returned row structure does not match the structure of the triggering table",
        )
    };
    if !matches!(value, Datum::Row(..) | Datum::Named(..)) {
        return Err(mismatch().into());
    }
    let mut fields = value.fields(resolver)?.into_iter();
    let mut row = original.to_vec();
    for (target, dest) in call.columns.iter().zip(&mut row) {
        let (_, ty, field) = fields.next().ok_or_else(mismatch)?;

        if ty.oid() != target.oid() {
            return Err(mismatch().into());
        }
        *dest = field.clone().return_value(resolver, ty.oid())?;
        if let Some(width) = target.max_chars().filter(|_| !dest.is_null()) {
            let text = resolver.output(dest, ty.oid())?;
            if text.chars().skip(width as usize).any(|c| c != ' ') {
                return Err(Diagnostic::error(
                    SqlState::STRING_DATA_RIGHT_TRUNCATION,
                    format!(
                        "value too long for type {}({width})",
                        ty.oid().display_name()
                    ),
                )
                .into());
            }
            *dest = resolver.input(text, ty.oid(), target.typmod())?;
        }
    }
    if fields.next().is_some() {
        return Err(mismatch().into());
    }
    Ok(Some(row))
}

pub(super) fn invoke(
    host: &dyn Host,
    call: Trigger<'_>,
) -> error::Result<Option<Vec<ScalarValue>>> {
    let resolver = call.types;
    let row_type = call.row_type.clone();
    let row_oid = row_type.oid();
    let operation = call.operation;
    let level = if call.old.is_some() || call.new.is_some() {
        "ROW"
    } else {
        "STATEMENT"
    };
    let when = match call.timing {
        sql_spi::TriggerTiming::Before => "BEFORE",
        sql_spi::TriggerTiming::After => "AFTER",
        sql_spi::TriggerTiming::InsteadOf => "INSTEAD OF",
    };
    let arguments = if call.arguments.is_empty() {
        ScalarValue::NULL
    } else {
        text(Array::vector(0, call.arguments.iter().cloned().map(Some).collect()).to_string())
    };
    let vars = [
        ("old", row_type.clone(), ScalarValue::NULL),
        ("new", row_type, ScalarValue::NULL),
        ("tg_name", Oid::NAME.sql_type(), text(&call.name)),
        ("tg_op", Oid::TEXT.sql_type(), text(operation)),
        ("tg_level", Oid::TEXT.sql_type(), text(level)),
        ("tg_when", Oid::TEXT.sql_type(), text(when)),
        (
            "tg_relid",
            Oid::OID.sql_type(),
            ScalarValue::bigint(i64::from(call.table_oid.0)),
        ),
        ("tg_relname", Oid::NAME.sql_type(), text(&call.table)),
        ("tg_table_name", Oid::NAME.sql_type(), text(&call.table)),
        ("tg_table_schema", Oid::NAME.sql_type(), text(call.schema)),
        (
            "tg_nargs",
            Oid::INT4.sql_type(),
            ScalarValue::bigint(call.arguments.len() as i64),
        ),
        ("tg_argv", Oid::TEXT_ARRAY.sql_type(), arguments),
    ];
    let names = vars.each_ref().map(|(name, _, _)| name.to_string());
    let types = vars.each_ref().map(|(_, ty, _)| ty.clone());
    let args = vars.map(|(_, _, value)| value);
    let program = Program::compile(
        resolver,
        call.source,
        call.function,
        &names,
        &types,
        Oid::TRIGGER,
        false,
    )?;
    let resolver = host.types();
    let mut frame = Frame::new(&program, resolver, &types, &args)?;
    let layout = &program.namespace.layouts[&row_oid];
    frame.slots[0] = image(resolver, row_oid, layout, call.old.as_deref())?;
    frame.slots[1] = image(resolver, row_oid, layout, call.new.as_deref())?;
    // A missing image starts with a known tuple descriptor. Assigning
    // NULL to the entire variable later discards that descriptor.
    let relation = |present: bool, stored: bool| Image {
        table_oid: if present {
            let id = if stored { call.table_oid.0 } else { 0 };
            Datum::Scalar(Oid::OID, ScalarValue::bigint(i64::from(id)))
        } else {
            Datum::Null
        },
        assigned: true,
    };
    frame.images = Some([
        relation(call.old.is_some(), true),
        relation(call.new.is_some(), matches!(call.timing, sql_spi::TriggerTiming::After)),
    ]);
    frame.routine_oid = call.oid;
    let signature = format!("{}()", call.function);
    let result = Execution {
        host,
        frame,
        signature: &signature,
    }
    .run();
    let value = result?.ok_or_else(|| {
        let mut error = Diagnostic::error(
            SqlState::FUNCTION_EXECUTED_NO_RETURN_STATEMENT,
            "control reached end of trigger procedure without RETURN",
        );
        error.context = Some(format!("PL/pgSQL function {signature}"));
        error
    })?;
    returned_row(resolver, &call, value)
}
