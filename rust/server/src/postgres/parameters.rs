// Copyright (c) 2025 OceanBase.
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

use super::{errors, ClientInfo, Login, PgWireError, PgWireResult, ProtocolSession, QueryHandler, Session};
use pgwire::api::auth::ServerParameterProvider;
use std::collections::HashMap;
use std::sync::Arc;

pub(crate) struct Provider;

impl ServerParameterProvider for Provider {
    fn server_parameters<C: ClientInfo>(&self, client: &C) -> Option<HashMap<String, String>> {
        if let Some(query) = client.session_extensions().get::<Arc<QueryHandler>>() {
            query.ensure_registered(client);
        }
        let session = client.session_extensions().get::<Arc<ProtocolSession>>()?;
        let params = session.lock().parameter_changes();
        Some(
            params
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value))
                .collect(),
        )
    }
}

impl Login {
    pub(super) fn admit(&self, client: &impl ClientInfo, role: &sql::LoginRole) -> PgWireResult<()> {
        let metadata = client.metadata();
        let mut session = self.session.lock();
        session
            .start_login(metadata.get("database").map(String::as_str), Some(role))
            .map_err(fatal)?;
        if let Some(options) = metadata.get("options") {
            apply_options(&mut session, options)?;
        }
        for (key, value) in metadata {
            match key.as_str() {
                "user" | "database" | "options" => continue,
                name if name.starts_with("_pq_.") => continue,
                _ => session.startup_parameter(key, value).map_err(fatal)?,
            }
        }
        client
            .session_extensions()
            .insert(Arc::clone(&self.session));
        client
            .session_extensions()
            .insert(Arc::clone(&self.query));
        Ok(())
    }
}

fn fatal(error: error::Error) -> PgWireError {
    match sql::into_diagnostic(error) {
        Ok(mut diagnostic) => {
            diagnostic.severity = sql_error::Severity::Fatal;
            errors::diagnostic(diagnostic)
        }
        Err(error) => PgWireError::IoError(error),
    }
}

// Startup options use backslash-escaped whitespace, not shell quoting.
fn apply_options(session: &mut Session, options: &str) -> PgWireResult<()> {
    let invalid = || {
        let mut diagnostic = sql_error::Diagnostic::error(
            sql_error::SqlState::INVALID_PARAMETER_VALUE,
            "expected -c name=value or --name=value in startup options",
        );
        diagnostic.severity = sql_error::Severity::Fatal;
        errors::diagnostic(diagnostic)
    };
    let mut words = Vec::new();
    let mut word = String::new();
    let mut chars = options.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            word.push(chars.next().ok_or_else(invalid)?);
        } else if c.is_ascii_whitespace() {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
        } else {
            word.push(c);
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    let mut args = words.iter();
    while let Some(arg) = args.next() {
        let setting = if arg == "-c" {
            args.next().ok_or_else(invalid)?.as_str()
        } else {
            arg.strip_prefix("-c")
                .or_else(|| arg.strip_prefix("--"))
                .ok_or_else(invalid)?
        };
        let (name, text) = setting.split_once('=').ok_or_else(invalid)?;
        session
            .startup_parameter(&name.replace('-', "_"), text)
            .map_err(fatal)?;
    }
    Ok(())
}
