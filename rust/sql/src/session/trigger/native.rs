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
        tx: Option<&Transaction>,
        library: &str,
        symbol: &str,
        input: &[u8],
    ) -> error::Result<Vec<u8>> {
        let host = self.native_host.as_ref().ok_or_else(|| {
            Diagnostic::error(
                SqlState::FEATURE_NOT_SUPPORTED,
                if input.starts_with(b"PGF2") {
                    "C scalar host is not configured"
                } else {
                    "C trigger host is not configured"
                },
            )
        })?;
        let probe = self.cancellation_probe();
        let control = match tx {
            Some(tx) => self.nested_control(tx, &probe)?,
            None => self.read_control(&probe, &self.instance.active_workers),
        };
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

    pub(in crate::session) fn type_io(
        &self, tx: Option<&Transaction>, routine: &catalog::TypeIo, datum: Option<&[u8]>,
    ) -> error::Result<Vec<u8>> {
        let size = routine.size;
        if size <= 0 { return Err(protocol_error()); }
        let direction = if routine.input { "input" } else { "output" };
        let mut request = format!("PGF2type_{direction}({size})\0").into_bytes();
        let op = match datum {
            None => b'V',
            Some(_) if routine.input => b'I',
            Some(_) => b'O',
        };
        request.push(op);
        if let Some(value) = datum {
            request.extend(size.to_be_bytes());
            if routine.input {
                terminated(&mut request, value)?;
            } else {
                if value.len() != size as usize { return Err(protocol_error()); }
                request.extend(value);
            }
        }
        let response = self.call_host(tx, &routine.library, &routine.symbol, &request)?;
        let bytes = response.strip_prefix(&[op]).ok_or_else(protocol_error)?;
        if (op == b'I' && bytes.len() != size as usize) || (op == b'V' && !bytes.is_empty()) {
            return Err(protocol_error());
        }
        Ok(bytes.to_vec())
    }

    pub(in crate::session) fn validate_native_scalar(
        &self,
        tx: &Transaction,
        library: &str,
        symbol: &str,
        args: &[SqlType],
        result: &SqlType,
        strict: bool,
    ) -> error::Result<()> {
        if args.len() > 100
            || args
                .iter()
                .chain([result])
                .any(|ty| ty.oid() != Oid::ANYELEMENT && !scalar_type(ty.oid()))
        {
            return Err(sql_error::unsupported());
        }
        let mut input = scalar_header(args, result, strict);
        input.push(b'V');
        if self.call_host(Some(tx), library, symbol, &input)? != b"V" {
            return Err(protocol_error());
        }
        Ok(())
    }

    pub(in crate::session) fn native_scalar(
        &self,
        tx: &Transaction,
        resolver: catalog::Resolver<'_, '_>,
        symbol: &str,
        def: &query::SqlFunction,
        element: Option<Oid>,
        args: &[ScalarValue],
    ) -> error::Result<ScalarValue> {
        let query::FunctionBody::Native { library, .. } = &def.body else {
            return Err(sql_error::invalid_row());
        };
        if def.args.len() != args.len() {
            return Err(sql_error::invalid_row());
        }
        let resolve = |ty: &SqlType| {
            if ty.oid() == Oid::ANYELEMENT {
                element
                    .filter(|oid| scalar_type(*oid))
                    .map(Oid::sql_type)
                    .ok_or_else(sql_error::unsupported)
            } else {
                Ok(ty.clone())
            }
        };
        let result = resolve(&def.result)?;
        let mut input = scalar_header(&def.args, &def.result, def.strict);
        input.push(b'F');
        input.extend(def.oid.0.to_be_bytes());
        input.extend(result.oid().0.to_be_bytes());
        input.push(def.strict as u8);
        input.extend((args.len() as u16).to_be_bytes());
        let mut ids = Vec::new();
        for (arg, ty) in args.iter().zip(&def.args) {
            let ty = resolve(ty)?;
            input.extend(ty.oid().0.to_be_bytes());
            write_value(&mut input, &ty, arg)?;
            if ty.oid() == Oid::OID && !arg.is_null() {
                let value = arg
                    .as_i64()
                    .map_err(physical_expr::Error::from)?
                    .ok_or_else(sql_error::invalid_row)?;
                ids.push(Oid(value as u32));
            }
        }
        write_catalog(&mut input, resolver, ids)?;
        let output = self.call_host(Some(tx), library, symbol, &input)?;
        let mut bytes = output.strip_prefix(b"F").ok_or_else(protocol_error)?;
        let value = if result.oid() == Oid::TEXT && bytes.first() == Some(&0) {
            bytes = &bytes[1..];
            ScalarValue::native_text(read_bytes(&mut bytes)?.into())
        } else {
            read_value(&result, &mut bytes)?
        };
        if !bytes.is_empty() {
            return Err(protocol_error());
        }
        Ok(value)
    }

    pub(in crate::session) fn validate_native_trigger(
        &self,
        tx: &Transaction,
        library: &str,
        symbol: &str,
    ) -> error::Result<()> {
        if self.call_host(Some(tx), library, symbol, b"PGT1V")? != b"V" {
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
        let output = self.call_host(Some(tx), library, symbol, &request)?;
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

// A helper process has no backend connection. Send the fixed type metadata
// reachable from OID arguments and cast edges in the statement's snapshot.
fn write_catalog(
    buf: &mut Vec<u8>,
    resolver: catalog::Resolver<'_, '_>,
    mut pending: Vec<Oid>,
) -> error::Result<()> {
    use sql_types::postgres::routines::{CastMethod, Coercion};
    let mut types = std::collections::BTreeMap::new();
    while let Some(id) = pending.pop() {
        if id == Oid::INVALID || types.contains_key(&id) {
            continue;
        }
        if let Some(row) = resolver.type_definition(id)? {
            pending.extend([row.typbasetype, row.typelem]);
            types.insert(id, row);
        }
    }
    let count = u16::try_from(types.len()).map_err(|_| sql_error::unsupported())?;
    buf.extend(count.to_be_bytes());
    for row in types.values() {
        buf.extend(row.oid.0.to_be_bytes());
        terminated(buf, row.typname.as_bytes())?;
        buf.extend(row.typnamespace.0.to_be_bytes());
        buf.extend(row.typowner.0.to_be_bytes());
        buf.extend((row.typlen as i16).to_be_bytes());
        buf.push(
            *row.typtype
                .as_bytes()
                .first()
                .ok_or_else(sql_error::invalid_row)?,
        );
        buf.push(
            *row.typcategory
                .as_bytes()
                .first()
                .ok_or_else(sql_error::invalid_row)?,
        );
        buf.push(row.typispreferred as u8);
        buf.push(row.typisdefined as u8);
        for id in [
            row.typrelid,
            row.typelem,
            row.typarray,
            row.typinput,
            row.typoutput,
        ] {
            buf.extend(id.0.to_be_bytes());
        }
        buf.push(row.typnotnull as u8);
        buf.extend(row.typbasetype.0.to_be_bytes());
        buf.extend((row.typtypmod as i32).to_be_bytes());
        buf.extend(row.typcollation.0.to_be_bytes());
    }
    let offset = buf.len();
    let mut edges = 0u32;
    buf.extend(edges.to_be_bytes());
    for &from in types.keys() {
        for &to in types.keys() {
            let Some(rule) = resolver.cast(from, to)? else {
                continue;
            };
            for id in [rule.oid, rule.source, rule.target, rule.function] {
                buf.extend(id.0.to_be_bytes());
            }
            buf.push(match rule.context {
                Coercion::Implicit => b'i',
                Coercion::Assignment => b'a',
                Coercion::Explicit => b'e',
            });
            buf.push(match rule.method {
                CastMethod::Binary => b'b',
                CastMethod::InputOutput => b'i',
                CastMethod::Function => b'f',
            });
            edges += 1;
        }
    }
    buf[offset..offset + 4].copy_from_slice(&edges.to_be_bytes());
    Ok(())
}

fn scalar_type(oid: Oid) -> bool {
    matches!(
        oid,
        Oid::BOOL
            | Oid::INT2
            | Oid::INT4
            | Oid::INT4_ARRAY
            | Oid::INT8
            | Oid::OID
            | Oid::FLOAT4
            | Oid::FLOAT8
            | Oid::TEXT
            | Oid::BYTEA
            | Oid::VARCHAR
            | Oid::BPCHAR
    )
}

// Authorize the declared ABI, including the null contract, on both CREATE
// and execution. Polymorphic arguments travel with concrete OIDs at call time.
fn scalar_header(args: &[SqlType], result: &SqlType, strict: bool) -> Vec<u8> {
    let mode = if strict { "strict" } else { "nullable" };
    let types = args
        .iter()
        .map(|ty| ty.oid().0.to_string())
        .collect::<Vec<_>>()
        .join(",");
    format!("PGF2{mode}({types})={}\0", result.oid().0).into_bytes()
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

fn write_int_array(buf: &mut Vec<u8>, raw: &[u8]) -> error::Result<()> {
    let array = sql_types::postgres::Array::parse(std::str::from_utf8(raw)?, Oid::INT4_ARRAY)
        .ok_or_else(sql_error::invalid_row)?;
    buf.push(array.dimensions.len() as u8);
    for dim in array.dimensions {
        buf.extend(dim.len.to_be_bytes());
        buf.extend(dim.lower.to_be_bytes());
    }
    for entry in array.elements {
        buf.push(entry.is_none() as u8);
        if let Some(s) = entry {
            let n = s.parse::<i32>().map_err(|_| sql_error::invalid_row())?;
            buf.extend(n.to_be_bytes());
        }
    }
    Ok(())
}

fn read_int_array(input: &mut &[u8]) -> error::Result<ScalarValue> {
    use sql_types::postgres::{Array, ArrayDimension};
    let [ndims] = take(input)?;
    if ndims as usize > Array::MAX_DIMENSIONS {
        return Err(protocol_error());
    }
    let mut count = usize::from(ndims != 0);
    let mut dimensions = Vec::new();
    for _ in 0..ndims {
        let len = i32::from_be_bytes(take(input)?);
        let lower = i32::from_be_bytes(take(input)?);
        if len <= 0 || lower.checked_add(len).is_none() {
            return Err(protocol_error());
        }
        count = count.checked_mul(len as usize).ok_or_else(protocol_error)?;
        dimensions.push(ArrayDimension { len, lower });
    }
    if count > input.len() {
        return Err(protocol_error());
    }
    let mut elements = Vec::new();
    for _ in 0..count {
        elements.push(match take::<1>(input)? {
            [0] => Some(i32::from_be_bytes(take(input)?).to_string()),
            [1] => None,
            _ => return Err(protocol_error()),
        });
    }
    let text = Array { dimensions, elements }.to_string();
    Ok(ScalarValue::binary(text.into_bytes().into()))
}

fn write_value(buf: &mut Vec<u8>, ty: &SqlType, datum: &ScalarValue) -> error::Result<()> {
    buf.push(datum.is_null() as u8);
    match datum.view(ty).map_err(|_| sql_error::invalid_row())? {
        Value::Null(_) => {}
        Value::Signed { value, .. } => buf.extend(value.to_be_bytes()),
        Value::Float32 { value, .. } => buf.extend(u64::from(value.to_bits()).to_be_bytes()),
        Value::Float64 { value, .. } => buf.extend(value.to_bits().to_be_bytes()),
        Value::Text { bytes, .. } | Value::Binary { bytes, .. } if ty.oid() == Oid::INT4_ARRAY => {
            write_int_array(buf, bytes)?;
        }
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

fn read_bytes<'a>(input: &mut &'a [u8]) -> error::Result<&'a [u8]> {
    let len = u32::from_be_bytes(take(input)?) as usize;
    let (bytes, rest) = input.split_at_checked(len).ok_or_else(protocol_error)?;
    *input = rest;
    Ok(bytes)
}

fn read_value(ty: &SqlType, input: &mut &[u8]) -> error::Result<ScalarValue> {
    match take::<1>(input)? {
        [1] => return Ok(ScalarValue::NULL),
        [0] => {}
        _ => return Err(protocol_error()),
    }
    Ok(match ty.oid() {
        Oid::INT4_ARRAY => read_int_array(input)?,
        Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR | Oid::BYTEA => {
            ScalarValue::from_bytes(ty, read_bytes(input)?).map_err(|_| protocol_error())?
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
