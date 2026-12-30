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

use super::{Access, Oid, PreparedMetadata, ScalarValue, Session, SqlType};
use sql_error::{Diagnostic, SqlState};
use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::HashMap;

pub struct WireInput<'a> {
    session: &'a Session,
    access: OnceCell<Access<'a>>,
}

impl Session {
    pub fn wire_input(&self) -> WireInput<'_> {
        WireInput {
            session: self,
            access: OnceCell::new(),
        }
    }

    pub fn prepare_wire(
        &mut self,
        source: &[u8],
        oids: &[u32],
    ) -> error::Result<Option<PreparedMetadata>> {
        self.reset_wait_limits();
        let view = self.wire_input();
        let mut types = HashMap::new();
        let hints = oids
            .iter()
            .map(|&id| match Oid(id) {
                Oid::INVALID | Oid::UNKNOWN => Ok(None),
                oid => view.parameter(oid, &mut types).map(Some),
            })
            .collect::<error::Result<Vec<_>>>()?;
        self.describe_in(source, &hints, &view)
    }
}

impl<'a> WireInput<'a> {
    pub(super) fn access(&self) -> error::Result<&Access<'a>> {
        if let Some(access) = self.access.get() {
            return Ok(access);
        }
        let access = self.session.read_access()?;
        Ok(self.access.get_or_init(|| access))
    }

    fn parameter(&self, oid: Oid, types: &mut HashMap<Oid, SqlType>) -> error::Result<SqlType> {
        if let Some(builtin) = oid.as_builtin() {
            if builtin.pseudo() || !builtin.sql_type().supports_value() {
                return Err(sql_error::unsupported());
            }
            return Ok(builtin.sql_type());
        }
        if let Some(ty) = types.get(&oid) {
            return Ok(ty.clone());
        }
        let resolver = self.access()?.resolver()?;
        if resolver.type_definition(oid)?.is_none() {
            return Err(Diagnostic::error(
                SqlState::INTERNAL_ERROR,
                format!("cache lookup failed for type {}", oid.0),
            )
            .into());
        }
        let ty = resolver.function_type(oid)?;
        if !ty.is_named_enum() && !ty.enum_element().is_some_and(SqlType::is_named_enum) {
            return Err(sql_error::unsupported());
        }
        types.insert(oid, ty.clone());
        Ok(ty)
    }

    pub fn refresh<'m>(
        &self,
        metadata: &'m PreparedMetadata,
    ) -> error::Result<Cow<'m, PreparedMetadata>> {
        let mut types = HashMap::new();
        let mut current = Cow::Borrowed(metadata);
        for (index, ty) in metadata.parameters.iter().enumerate() {
            if let Some(ty) = ty.as_ref().filter(|ty| !ty.oid().is_builtin()) {
                let resolved = self.parameter(ty.oid(), &mut types)?;
                if &resolved != ty {
                    current.to_mut().parameters[index] = Some(resolved);
                }
            }
        }
        Ok(current)
    }

    pub fn validate(&self, source: &[u8], metadata: &PreparedMetadata) -> error::Result<()> {
        if !metadata.columns.is_empty() {
            let current = self
                .session
                .describe_in(source, &metadata.parameters, self)?
                .ok_or_else(sql_error::syntax)?;
            metadata.validate_result(&current.columns)?;
        }
        Ok(())
    }

    pub fn bind_names(
        &self,
        metadata: &PreparedMetadata,
        values: Vec<ScalarValue>,
    ) -> error::Result<Vec<ScalarValue>> {
        let types = metadata.binding_parameters();
        if crate::relation_names::has_names(types, &values) {
            return Ok(crate::relation_names::bind(self.access()?, types, &values)?.into_owned());
        }
        Ok(values)
    }

    pub fn input(&self, text: &str, ty: &SqlType) -> error::Result<ScalarValue> {
        if ty.is_named_enum() {
            let member = binding::catalog::enum_input(self.access()?.resolver()?, ty, text)?;
            return ScalarValue::named_enum(ty, member).map_err(|_| sql_error::invalid_row());
        }
        Ok(self.session.parse_temporal_parameter(text, ty)?)
    }
}
