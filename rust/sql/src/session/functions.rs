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

//! Runtime services for catalog-bound scalar calls. Arguments have already
//! passed through normal overload selection, casts and expression evaluation.

use super::{environment::SessionEnvironment, Session};
use crate::{rows::Access, system_view};
use scalar::{Error, EvalContext, SessionFunctions};
use sql_types::postgres::routines::SessionFunction;
use std::cell::RefCell;
use values::ScalarValue;

/// Only a successful execution publishes its changes. A retry gets a new
/// instance and cannot observe changes from the failed attempt.
pub(crate) struct Functions<'a> {
    access: &'a Access<'a>,
    client_id: u32,
    changes: RefCell<Option<SessionEnvironment>>,
}

impl<'a> Functions<'a> {
    pub(crate) fn new(access: &'a Access<'a>, client_id: u32) -> Self {
        Self {
            access, client_id,
            changes: RefCell::default(),
        }
    }

    pub(crate) fn context(&self) -> EvalContext<'_> {
        EvalContext { session: Some(self), ..Default::default() }
    }

    pub(super) fn changes(self) -> Option<SessionEnvironment> {
        self.changes.into_inner()
    }
}

fn text(value: &ScalarValue) -> Result<&str, Error> {
    let bytes = value.as_bytes()?.ok_or(Error::TypeMismatch)?;
    std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)
}

fn backend_ids(array: &str) -> Result<Vec<u32>, Error> {
    let items = array.trim().strip_prefix('{').and_then(|s| s.strip_suffix('}'))
        .ok_or(Error::InvalidIntegerText)?;
    if items.trim().is_empty() {
        return Ok(Vec::new());
    }
    items.split(',').map(|id| {
        id.trim().parse::<i32>().map(|id| id as u32).map_err(|_| Error::InvalidIntegerText)
    }).collect()
}

impl SessionFunctions for Functions<'_> {
    fn call(&self, function: SessionFunction, arguments: &[ScalarValue]) -> Result<ScalarValue, Error> {
        let instance = self.access.instance;
        if function != SessionFunction::SetConfig && arguments.iter().any(ScalarValue::is_null) {
            return Ok(ScalarValue::NULL);
        }
        Ok(match (function, arguments) {
            (SessionFunction::BackendPid, []) => ScalarValue::bigint(self.client_id as i32 as i64),
            (SessionFunction::IsBlocked, [pid, candidates]) => {
                let client = pid.as_i64()?.ok_or(Error::TypeMismatch)? as u32;
                let owners = backend_ids(text(candidates)?)?;
                ScalarValue::boolean(instance.engine().client_is_blocked_by(client, &owners))
            }
            (SessionFunction::CurrentSetting, [key, rest @ ..]) => {
                let name = text(key)?;
                let changes = self.changes.borrow();
                let environment = changes.as_ref().unwrap_or(&instance.environment);
                if name.eq_ignore_ascii_case("search_path") {
                    system_view::text(environment.path_setting())
                } else if name.eq_ignore_ascii_case("application_name") {
                    system_view::text(environment.application())
                } else if matches!(rest, [missing_ok] if missing_ok.as_i64()? == Some(1)) {
                    ScalarValue::NULL
                } else {
                    return Err(Error::UnknownSetting);
                }
            }
            (SessionFunction::SetConfig, [key, value, local]) => {
                if key.is_null() || !text(key)?.eq_ignore_ascii_case("application_name") {
                    return Err(Error::UnknownSetting);
                }
                let local = local.as_i64()?.unwrap_or(0) != 0;
                let value: String = value.as_bytes()?.unwrap_or_default().iter().take(63)
                    .map(|&byte| if (32..127).contains(&byte) { byte as char } else { '?' })
                    .collect();
                self.changes.borrow_mut().get_or_insert_with(|| instance.environment.clone())
                    .set_application(&value, local, true);
                system_view::text(value)
            }
            _ => return Err(Error::InvalidProgram),
        })
    }
}

impl Session {
    pub(super) fn publish_settings(&mut self, changes: Option<SessionEnvironment>) {
        if let Some(mut environment) = changes {
            if self.active.is_none() {
                environment.finish(true);
            }
            self.instance.environment = environment;
        }
    }
}
