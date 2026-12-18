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

//! Session functions borrow the same statement attempt as other calls.

use crate::{FunctionCall, FunctionError};
use sql_session::SettingScope;
use sql_types::{postgres::routines::SessionFunction, Oid};
use std::borrow::Cow;
use values::ScalarValue;

pub(crate) fn pg_typeof(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    Ok(ScalarValue::bigint(call.argument_type(0)?.oid().into()))
}

// Both bare NULL and unconstrained string literals reach ANY as UNKNOWN.
// Only a string literal has a text representation with a character set.
fn argument_collation(
    call: &FunctionCall<'_>,
) -> Result<Option<charset::TextCollation>, FunctionError> {
    let argument = call.argument_type(0)?;
    if argument.oid() == Oid::UNKNOWN && call.is_null(0)? {
        Ok(None)
    } else {
        Ok(argument.text_collation())
    }
}

pub(crate) fn charset(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    match argument_collation(call)? {
        Some(rule) => call.text_result(rule.charset().sql_name()),
        None => Ok(ScalarValue::NULL),
    }
}

pub(crate) fn collation(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let rule = argument_collation(call)?;
    call.text_result(rule.map_or("binary", |rule| rule.sql_name()))
}

pub(crate) fn pg_collation_for(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    use sql_types::Oid;
    match call.argument_type(0)?.collation_oid() {
        Oid::DEFAULT_COLLATION => call.text_result(r#""default""#),
        Oid::C_COLLATION => call.text_result(r#""C""#),
        Oid::POSIX_COLLATION => call.text_result(r#""POSIX""#),
        _ => Ok(ScalarValue::NULL),
    }
}

pub(crate) fn current_schema(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    if let Some(result) = call
        .context()
        .services
        .session_value(SessionFunction::CurrentSchema, call.arguments())
    {
        return result;
    }
    match call.context().services.creation_namespace()? {
        Some(namespace) => call.text_result(namespace),
        None => Ok(ScalarValue::NULL),
    }
}

pub(crate) fn pg_backend_pid(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    Ok(ScalarValue::integer(
        call.context().session.client_id() as i32
    ))
}

pub(crate) fn pg_isolation_test_session_is_blocked(
    call: &FunctionCall<'_>,
) -> Result<ScalarValue, FunctionError> {
    let client = call.int4(0)? as u32;
    let owners = backend_ids(&call.text(1)?)?;
    Ok(ScalarValue::boolean(
        call.context()
            .services
            .client_is_blocked_by(client, &owners)?,
    ))
}

fn backend_ids(array: &str) -> Result<Vec<u32>, FunctionError> {
    let items = array
        .trim()
        .strip_prefix('{')
        .and_then(|items| items.strip_suffix('}'))
        .ok_or(FunctionError::InvalidIntegerText)?;
    if items.trim().is_empty() {
        return Ok(Vec::new());
    }
    items
        .split(',')
        .map(|id| {
            id.trim()
                .parse::<i32>()
                .map(|id| id as u32)
                .map_err(|_| FunctionError::InvalidIntegerText)
        })
        .collect()
}

pub(crate) fn current_setting(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    setting(call, false)
}

pub(crate) fn current_setting_missing_ok(
    call: &FunctionCall<'_>,
) -> Result<ScalarValue, FunctionError> {
    setting(call, call.value(1)?.as_i64()? == Some(1))
}

fn setting(call: &FunctionCall<'_>, missing_ok: bool) -> Result<ScalarValue, FunctionError> {
    if let Some(result) = call
        .context()
        .services
        .session_value(SessionFunction::CurrentSetting, call.arguments())
    {
        return result;
    }
    match call.context().session.setting(&call.text(0)?) {
        Some(value) => call.text_result(&value),
        None if missing_ok => Ok(ScalarValue::NULL),
        None => Err(FunctionError::UnknownSetting),
    }
}

pub(crate) fn set_config(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    if let Some(result) = call
        .context()
        .services
        .session_value(SessionFunction::SetConfig, call.arguments())
    {
        return result;
    }
    if call.is_null(0)? {
        return Err(FunctionError::UnknownSetting);
    }
    let name = call.text(0)?;
    let value = if call.is_null(1)? {
        Cow::Borrowed("")
    } else {
        call.text(1)?
    };
    let scope = if call.value(2)?.as_i64()?.unwrap_or(0) != 0 {
        SettingScope::Local
    } else {
        SettingScope::Session
    };
    call.context().session.stage_setting(&name, &value, scope)?;
    setting(call, false)
}
