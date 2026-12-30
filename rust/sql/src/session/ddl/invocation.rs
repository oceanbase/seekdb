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

//! Settings for one routine invocation. A failed call drops its private
//! changes. Only the caller can publish changes after successful completion.

use super::{Notices, Session};
use crate::session::{functions::AttemptSettings, Access};
use sql_error::{Diagnostic, SqlState};
use variables::SessionSettings;

pub(super) enum InvocationSettings<'a> {
    Shared(&'a AttemptSettings),
    Function { parent: &'a AttemptSettings, local: AttemptSettings },
    Isolated(AttemptSettings),
}

impl<'a> InvocationSettings<'a> {
    pub(super) fn function(parent: &'a AttemptSettings, settings: SessionSettings) -> Self {
        Self::Function { parent, local: AttemptSettings::new(Some(Box::new(settings))) }
    }

    pub(super) fn changes(&self) -> &AttemptSettings {
        match self {
            Self::Shared(parent) => parent,
            Self::Function { local, .. } | Self::Isolated(local) => local,
        }
    }

    // Consume the frame exactly once. Restore function SET options before
    // returning any persistent SET changes to the surrounding statement.
    pub(super) fn finish(self) -> error::Result<()> {
        if let Self::Function { parent, local } = self {
            let mut updated = local.into_inner().ok_or_else(sql_error::invalid_row)?;
            updated.exit_function();
            parent.replace(Some(updated));
        }
        Ok(())
    }
}

impl Session {
    pub(super) fn trigger_settings<'a>(&self, pending: Option<&'a AttemptSettings>) -> InvocationSettings<'a> {
        let active = self.execution_settings();
        match pending {
            Some(shared) if !self.security_definer.get()
                && !self.security_restricted.get()
                && active.current_role() == self.settings.current_role() => InvocationSettings::Shared(shared),
            _ => {
                let frame = pending
                    .and_then(|shared| shared.borrow().as_deref()
                        .map(|settings| settings.with_execution_identity(active)))
                    .unwrap_or_else(|| active.clone());
                InvocationSettings::Isolated(AttemptSettings::new(Some(Box::new(frame))))
            }
        }
    }

    // proconfig stores names. A drop, rename, or membership change since
    // CREATE FUNCTION must be visible to the invocation.
    pub(super) fn function_role(
        &self,
        resolver: catalog::Resolver<'_, '_>,
        name: &str,
        definition: Option<&mut Notices>,
    ) -> error::Result<Option<(u32, String, bool)>> {
        if name == "none" {
            return Ok(None);
        }
        let (role, superuser) = match resolver.role_identity(name) {
            Ok(identity) => identity,
            Err(catalog::Error::MissingMember("role", _)) => {
                let message = format!(r#"role "{name}" does not exist"#);
                if let Some(notices) = definition {
                    notices.push((SqlState::UNDEFINED_OBJECT, message.clone()));
                }
                return Err(Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, message).into());
            }
            Err(error) => return Err(error.into()),
        };
        if !self.can_set_role(resolver, role)? {
            if let Some(notices) = definition {
                notices.push((SqlState::INSUFFICIENT_PRIVILEGE,
                    format!(r#"permission will be denied to set role "{name}""#)));
            }
            return Err(Diagnostic::error(SqlState::INSUFFICIENT_PRIVILEGE,
                format!(r#"permission denied to set role "{name}""#)).into());
        }
        Ok(Some((role.0, name.to_owned(), superuser)))
    }

    pub(super) fn function_parameters(
        &self,
        outer: &Access<'_>,
        block: &catalog::BlockFunction,
        caller: &SessionSettings,
    ) -> error::Result<SessionSettings> {
        let mut settings = caller.clone();
        let mut role = None;
        let mut options = Vec::with_capacity(block.config.len());
        for item in &block.config {
            let (name, raw) = item.split_once('=').ok_or(catalog::Error::InvalidCatalog)?;
            if name == variables::Key::Role.name() {
                role = Some(raw);
                continue;
            }
            let key = Self::session_key(name.as_bytes())?;
            let value = Self::parse_parameter(&settings, key, raw)?;
            options.push((key, value));
        }
        settings.enter_function(options);
        if let Some(name) = role {
            if block.definer || self.security_definer.get() {
                return Err(Diagnostic::error(SqlState::INSUFFICIENT_PRIVILEGE,
                    r#"cannot set parameter "role" within security-definer function"#).into());
            }
            self.check_restricted(r#"set parameter "role""#)?;
            let identity = self.function_role(outer.resolver()?, name, None)?;
            settings.set_identity(false, identity, false, true);
        } else if block.definer {
            let resolver = outer.resolver()?;
            let user = resolver.user_name(block.role)?;
            let (id, superuser) = resolver.role_identity(&user)?;
            if id != block.role {
                return Err(catalog::Error::RoleNotFound.into());
            }
            settings.set_identity(false, Some((id.0, user, superuser)), false, true);
        }
        Ok(settings)
    }
}
