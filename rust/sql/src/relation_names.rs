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

use crate::rows::Access;
use binding::catalog::lookup_regclass as lookup;
use sql_types::Oid;
use std::{borrow::Cow, cell::RefCell, collections::BTreeMap, sync::Arc};
use values::ScalarValue;

fn object_parameters<'a>(
    types: binding::state::Parameters<'a>,
    values: &'a [ScalarValue],
) -> impl Iterator<Item = (usize, Oid, Oid, &'a [u8])> + 'a {
    types.types().unwrap_or_default().iter().zip(values).enumerate().filter_map(|(slot, (ty, value))| {
        let kind = ty.as_ref()?.builtin()?;
        let element = kind.array_element().unwrap_or(kind);
        if !element.is_reg_type() {
            return None;
        }
        Some((slot, kind, element, value.as_bytes().ok()??))
    })
}

pub(super) fn has_names(types: binding::state::Parameters<'_>, values: &[ScalarValue]) -> bool {
    object_parameters(types, values).next().is_some()
}

pub(super) fn bind<'a>(
    access: &Access<'_>,
    types: binding::state::Parameters<'_>,
    values: &'a [ScalarValue],
) -> error::Result<Cow<'a, [ScalarValue]>> {
    let mut bound = Cow::Borrowed(values);
    for (slot, kind, element, bytes) in object_parameters(types, values) {
        let text = std::str::from_utf8(bytes).map_err(|_| physical_expr::Error::InvalidText)?;
        if kind != element && sql_types::postgres::Array::visit(text, kind, |item| {
            item.is_none_or(|s| s.parse::<u32>().is_ok()).then_some(())
        }).is_some() {
            continue;
        }
        let binder = binding::state::Binder::simple(access.resolver()?);
        let resolve = |s: &str| binding::reg_input(&binder, element, s);
        bound.to_mut()[slot] = if kind == element {
            ScalarValue::bigint(resolve(text)?.into())
        } else {
            let ids = binding::catalog::object_array_input(text, resolve)?;
            ScalarValue::binary(ids.into_bytes().into())
        };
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
        let access = self.access.ok_or(catalog::Error::InvalidCatalog)?;
        let pending = access.statement_settings.map(|settings| settings.borrow());
        self.label_with_settings(oid, pending.as_deref().and_then(Option::as_deref))
    }

    fn label_with_settings(&self, oid: Oid, settings: Option<&variables::SessionSettings>) -> error::Result<Arc<str>> {
        if oid == Oid::INVALID { return Ok("-".into()); }
        let access = self.access.ok_or(catalog::Error::InvalidCatalog)?;
        if settings.is_none() {
            if let Some(name) = self.labels.borrow().get(&oid) {
                return Ok(name.clone());
            }
        }
        let resolver = access.runtime_resolver(settings)?;
        let label: Arc<str> = match resolver.relation_label(oid)? {
            Some(name) => name.into(),
            None => return Ok(oid.to_string().into()),
        };
        if settings.is_none() {
            self.labels.borrow_mut().insert(oid, label.clone());
        }
        Ok(label)
    }

    pub(crate) fn convert(&self, value: &ScalarValue, settings: Option<&variables::SessionSettings>) -> error::Result<ScalarValue> {
        use physical_expr::Error;
        match (value.as_i64(),value.as_bytes()) {
            (Ok(Some(n)),_) => {
                let label = self
                    .label_with_settings(Oid::try_from(n).map_err(|_| Error::InvalidText)?, settings)
                    .map_err(|_| Error::InvalidRow)?;
                Ok(ScalarValue::binary(label.as_bytes().into()))
            }
            (_,Ok(Some(bytes)))=>{
                let text = std::str::from_utf8(bytes)
                    .map_err(|_| Error::InvalidText)?
                    .trim();
                let access = self.access.ok_or(Error::MissingInput)?;
                let resolver = access.runtime_resolver(settings)
                    .map_err(|_| Error::InvalidRow)?;
                let oid = lookup(resolver, text)?;
                Ok(ScalarValue::bigint(oid.into()))
            }
            _ => Err(Error::TypeMismatch.into()),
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
