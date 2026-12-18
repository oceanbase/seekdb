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

//! Input and output of relation references share the executing statement's
//! snapshot and search path. Names never enter the reusable query plan.
use crate::rows::Access;
use binding::catalog::{regclass_input as input, lookup_regclass as lookup};
use sql_types::{Oid, SqlType};
use std::{borrow::Cow, cell::RefCell, collections::BTreeMap, sync::Arc};
use values::ScalarValue;

pub(super) fn bind<'a>(
    access: &Access<'_>,
    types: binding::state::Parameters<'_>,
    values: &'a [ScalarValue],
) -> error::Result<Cow<'a, [ScalarValue]>> {
    let mut bound = Cow::Borrowed(values);
    if let binding::state::Parameters::Prepared(types) = types {
        for (slot, (ty, value)) in types.iter().zip(values).enumerate() {
            let Some(kind @ (Oid::REGCLASS | Oid::REGCLASS_ARRAY | Oid::REGTYPE_ARRAY)) = ty.as_ref().and_then(SqlType::builtin) else {
                continue;
            };
            let Ok(Some(bytes)) = value.as_bytes() else { continue };
            let text = std::str::from_utf8(bytes).map_err(|_| scalar::Error::InvalidText)?;
            let resolver = access.resolver()?;
            bound.to_mut()[slot] = if kind == Oid::REGCLASS {
                ScalarValue::bigint(input(resolver, text)?.into())
            } else {
                let ids = binding::catalog::object_array_input(text, |s| {
                    if kind == Oid::REGTYPE_ARRAY {
                        binding::regtype_input(&binding::state::Binder::simple(resolver), s)
                    } else { input(resolver, s) }
                })?;
                ScalarValue::binary(ids.into_bytes().into())
            };
        }
    }
    Ok(bound)
}

#[derive(Default)]
pub struct RelationNames<'a> {
    access: Option<&'a Access<'a>>,
    labels: RefCell<BTreeMap<Oid, Arc<str>>>,
}

impl<'a> RelationNames<'a> {
    pub(crate) fn new(access: &'a Access<'a>) -> Self {
        Self {
            access: Some(access),
            ..Self::default()
        }
    }

    pub fn label(&self, oid: Oid) -> error::Result<Arc<str>> {
        if oid == Oid::INVALID {
            return Ok("-".into());
        }
        if let Some(name) = self.labels.borrow().get(&oid) {
            return Ok(name.clone());
        }
        let resolver = self
            .access
            .ok_or(catalog::Error::InvalidCatalog)?
            .resolver()?;
        let label: Arc<str> = match resolver.relation_label(oid)? {
            Some(name) => name.into(),
            None => return Ok(oid.to_string().into()),
        };
        self.labels.borrow_mut().insert(oid, label.clone());
        Ok(label)
    }

    pub(crate) fn convert(&self, value: &ScalarValue) -> Result<ScalarValue, scalar::Error> {
        use scalar::Error;
        match (value.as_i64(),value.as_bytes()) {
            (Ok(Some(n)),_) => {
                let label = self
                    .label(Oid::try_from(n).map_err(|_| Error::InvalidText)?)
                    .map_err(|_| Error::InvalidRow)?;
                Ok(ScalarValue::binary(label.as_bytes().into()))
            }
            (_,Ok(Some(bytes)))=>{
                let text = std::str::from_utf8(bytes)
                    .map_err(|_| Error::InvalidText)?
                    .trim();
                let resolver = self
                    .access
                    .ok_or(Error::MissingInput)?
                    .resolver()
                    .map_err(|_| Error::InvalidRow)?;
                let oid = lookup(resolver, text)
                    .map_err(|_| Error::InvalidText)?
                    .ok_or(Error::UndefinedRelation)?;
                Ok(ScalarValue::bigint(oid.into()))
            }
            _ => Err(Error::TypeMismatch),
        }
    }
}

/// Statement-local regproc display names. SQL casts and the wire encoder share
/// one map, built only for statements that request a procedure name.
pub(crate) struct ProcedureLabels(std::collections::BTreeMap<Oid, String>);

impl ProcedureLabels {
    pub(crate) fn load(resolver: ::catalog::Resolver<'_, '_>) -> error::Result<Self> {
        Ok(Self(resolver.procedure_labels()?))
    }

    pub(crate) fn label(&self, oid: Oid) -> std::borrow::Cow<'_, str> {
        if oid == Oid::INVALID {
            return "-".into();
        }
        self.0.get(&oid).map_or_else(|| oid.to_string().into(), |name| name.as_str().into())
    }
}
