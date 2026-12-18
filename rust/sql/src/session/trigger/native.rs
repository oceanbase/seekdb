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

//! SQL owns trigger dispatch and the typed row format. Only the server
//! knows which extension entry points are installed or how to run them.
use super::{Call, Returned, Session, Target};
use catalog_types::{Column, ColumnVisibility};
use engine::Transaction;
use sql_error::{Diagnostic, SqlState};
use sql_types::{Oid, SqlType};
use std::sync::Arc;
use values::{ScalarValue, ScalarValueView as Value};

pub trait INativeTriggerHost: Send + Sync {
    fn call(
        &self,
        library: &str,
        symbol: &str,
        input: &[u8],
        check: &dyn Fn() -> error::Result<()>,
    ) -> error::Result<Vec<u8>>;
}

impl Session {
    pub fn with_trigger_host(mut self, host: Option<Arc<dyn INativeTriggerHost>>) -> Self {
        self.native_host = host;
        self
    }

    fn call_host(
        &self,
        tx: &Transaction,
        library: &str,
        symbol: &str,
        input: &[u8],
    ) -> error::Result<Vec<u8>> {
        let host = self.native_host.as_ref().ok_or_else(|| {
            Diagnostic::error(
                SqlState::FEATURE_NOT_SUPPORTED,
                "C trigger host is not configured",
            )
        })?;
        let probe = self.cancellation_probe();
        let control = self.nested_control(tx, &probe)?;
        let output = host.call(library, symbol, input, &|| Ok(control.check()?))?;
        control.check()?;
        if let [b'E', rest @ ..] = &output[..] {
            let (state, message) = rest.split_first_chunk::<5>().ok_or_else(protocol_error)?;
            let state = std::str::from_utf8(state)
                .ok()
                .and_then(SqlState::from_condition)
                .filter(|s| *s != SqlState::SUCCESSFUL_COMPLETION)
                .ok_or_else(protocol_error)?;
            return Err(Diagnostic::error(
                state,
                std::str::from_utf8(message).map_err(|_| protocol_error())?,
            )
            .into());
        }
        Ok(output)
    }

    pub(in crate::session) fn validate_native_trigger(
        &self,
        tx: &Transaction,
        library: &str,
        symbol: &str,
    ) -> error::Result<()> {
        if self.call_host(tx, library, symbol, b"PGT1V")? != b"V" {
            return Err(protocol_error());
        }
        Ok(())
    }

    pub(super) fn native_trigger(
        &self,
        tx: &Transaction,
        library: &str,
        symbol: &str,
        call: &Call<'_>,
    ) -> error::Result<Returned> {
        if !call.relations.is_empty() {
            return Err(sql_error::unsupported());
        }
        let request = encode(call)?;
        let output = self.call_host(tx, library, symbol, &request)?;
        match &output[..] {
            b"N" => Ok(Returned::Null),
            b"P" => Ok(Returned::Old),
            [b'R', bytes @ ..] => {
                let mut tuple = bytes;
                // Hidden storage fields never cross the process boundary.
                let mut result = call.new.ok_or_else(protocol_error)?.to_vec();
                for (index, column) in visible(call.table) {
                    let value = read_value(&column.column_type.sql_type, &mut tuple)?;
                    *result.get_mut(index).ok_or_else(protocol_error)? = value;
                }
                if !tuple.is_empty() {
                    return Err(protocol_error());
                }
                Ok(Returned::Tuple(result))
            }
            _ => Err(protocol_error()),
        }
    }
}

fn visible(table: Target<'_>) -> impl Iterator<Item = (usize, &Column)> {
    table
        .columns()
        .iter()
        .enumerate()
        .filter(|(_, c)| c.visibility == ColumnVisibility::Visible)
}

fn protocol_error() -> error::Error {
    Diagnostic::error(
        SqlState::TRIGGER_PROTOCOL_VIOLATED,
        "invalid C trigger host response",
    )
    .into()
}

fn terminated(buf: &mut Vec<u8>, value: &[u8]) -> error::Result<()> {
    if value.contains(&0) {
        return Err(sql_error::invalid_row());
    }
    buf.extend(value);
    buf.push(0);
    Ok(())
}

// Versioned, one request per process. The receiver uses PostgreSQL's
// pq_getmsg* primitives, with network byte order and NUL-terminated names.
fn encode(call: &Call<'_>) -> error::Result<Vec<u8>> {
    let mut buf = b"PGT1T".to_vec();
    let trigger = call.trigger;
    buf.extend(trigger.oid.0.to_be_bytes());
    buf.extend(trigger.function.0.to_be_bytes());
    terminated(&mut buf, trigger.name.as_bytes())?;
    buf.extend([
        trigger.event_mask(),
        trigger.mode.code().as_bytes()[0],
        trigger.inherited as u8,
    ]);
    buf.extend(trigger.constraint.0.to_be_bytes());
    let (deferrable, deferred) = trigger.constraint_timing.flags();
    buf.extend([deferrable as u8, deferred as u8, call.event as u8]);
    buf.extend((trigger.arguments.len() as u16).to_be_bytes());
    for arg in &trigger.arguments {
        terminated(&mut buf, arg.as_bytes())?;
    }

    let table = call.table;
    buf.extend(table.oid().0.to_be_bytes());
    terminated(&mut buf, table.name().as_bytes())?;
    buf.push(match table {
        Target::View(_) => b'v',
        Target::Table(t) if t.is_partitioned() => b'p',
        Target::Table(_) => b'r',
    });
    let count = u16::try_from(visible(table).count()).map_err(|_| sql_error::unsupported())?;
    buf.extend(count.to_be_bytes());
    for (_, column) in visible(table) {
        let ty = &column.column_type.sql_type;
        terminated(&mut buf, &column.name)?;
        buf.extend(ty.oid().0.to_be_bytes());
        buf.extend(ty.typmod().to_be_bytes());
        buf.extend(ty.collation_oid().0.to_be_bytes());
        buf.push(column.not_null_for_read as u8);
        buf.push(if column.generated { b's' } else { 0 });
        buf.push(
            (call.event == catalog::TriggerEvent::Update && call.assigned.contains(&column.id))
                as u8,
        );
    }
    buf.extend((trigger.columns.len() as u16).to_be_bytes());
    for id in &trigger.columns {
        let slot = visible(table)
            .position(|(_, c)| c.id == *id)
            .ok_or_else(sql_error::invalid_row)?;
        buf.extend((slot as u16 + 1).to_be_bytes());
    }
    for row in [call.old, call.new].into_iter().flatten() {
        for (index, column) in visible(table) {
            let datum = row.get(index).ok_or_else(sql_error::invalid_row)?;
            write_value(&mut buf, &column.column_type.sql_type, datum)?;
        }
    }
    Ok(buf)
}

fn write_value(buf: &mut Vec<u8>, ty: &SqlType, datum: &ScalarValue) -> error::Result<()> {
    buf.push(datum.is_null() as u8);
    match datum.view(ty).map_err(|_| sql_error::invalid_row())? {
        Value::Null(_) => {}
        Value::Signed { value, .. } => buf.extend(value.to_be_bytes()),
        Value::Float32 { value, .. } => buf.extend(u64::from(value.to_bits()).to_be_bytes()),
        Value::Float64 { value, .. } => buf.extend(value.to_bits().to_be_bytes()),
        Value::Text { bytes, .. } | Value::Binary { bytes, .. } => {
            let len = u32::try_from(bytes.len()).map_err(|_| sql_error::unsupported())?;
            buf.extend(len.to_be_bytes());
            buf.extend(bytes);
        }
        _ => return Err(sql_error::unsupported()),
    }
    Ok(())
}

fn take<const N: usize>(input: &mut &[u8]) -> error::Result<[u8; N]> {
    let (value, rest) = input.split_first_chunk::<N>().ok_or_else(protocol_error)?;
    *input = rest;
    Ok(*value)
}

fn read_value(ty: &SqlType, input: &mut &[u8]) -> error::Result<ScalarValue> {
    match take::<1>(input)? {
        [1] => return Ok(ScalarValue::NULL),
        [0] => {}
        _ => return Err(protocol_error()),
    }
    Ok(match ty.oid() {
        Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR | Oid::BYTEA => {
            let len = u32::from_be_bytes(take(input)?) as usize;
            let (bytes, rest) = input.split_at_checked(len).ok_or_else(protocol_error)?;
            *input = rest;
            ScalarValue::from_bytes(ty, bytes).map_err(|_| protocol_error())?
        }
        Oid::FLOAT4 => {
            let word = u64::from_be_bytes(take(input)?);
            ScalarValue::float(f32::from_bits(
                word.try_into().map_err(|_| protocol_error())?,
            ))
        }
        Oid::FLOAT8 => ScalarValue::double(f64::from_be_bytes(take(input)?)),
        _ => Value::signed_with_type(ty, i64::from_be_bytes(take(input)?))
            .map_err(|_| protocol_error())?
            .into_owned(),
    })
}
