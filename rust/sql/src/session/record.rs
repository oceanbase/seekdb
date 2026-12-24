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

use super::Access;
use catalog::{Oid, Resolver};
use sql_error::{Diagnostic, SqlState};
use sql_spi::Slot;
use std::collections::BTreeMap;

#[derive(Default, Clone)]
pub(super) struct RecordCasts(BTreeMap<Oid, Descriptor>);

#[derive(Clone)]
struct Descriptor {
    generation: i64,
    fields: Vec<Slot>,
    argument_of: Option<Oid>,
}

impl RecordCasts {
    pub(super) fn capture(
        resolver: Resolver<'_, '_>,
        node: &parser::Node,
        constants_only: bool,
    ) -> error::Result<Self> {
        let mut names = std::collections::BTreeSet::new();
        for expr in node.expression_nodes() {
            let Some((value, schema, name, _)) = expr.named_cast() else {
                continue;
            };
            if !constants_only
                || value.literal().is_some()
                || value.row_expression().is_some_and(|fields| {
                    fields.iter().all(|f| {
                        f.literal().is_some()
                            || f.named_cast().is_some_and(|(v, ..)| v.literal().is_some())
                    })
                })
            {
                names.insert((schema, name));
            }
        }
        let mut records = Self::default();
        for (schema, name) in names {
            let Some(oid) = resolver.type_oid(schema, name)? else {
                continue;
            };
            if oid.is_builtin() {
                continue;
            }
            let Some(def) = resolver.type_definition(oid)? else {
                continue;
            };
            if def.typtype != "c" {
                continue;
            }
            records.observe(resolver, oid)?;
        }
        if constants_only && !records.is_empty() {
            records.identify_arguments(resolver, node)?;
        }
        Ok(records)
    }

    pub(super) fn observe(&mut self, resolver: Resolver<'_, '_>, oid: Oid) -> error::Result<()> {
        if let std::collections::btree_map::Entry::Vacant(entry) = self.0.entry(oid) {
            entry.insert(Descriptor {
                generation: resolver.composite_generation(oid)?,
                fields: resolver.composite_slots(oid)?,
                argument_of: None,
            });
        }
        Ok(())
    }

    fn identify_arguments(
        &mut self,
        resolver: Resolver<'_, '_>,
        node: &parser::Node,
    ) -> error::Result<()> {
        for reference in node.expression_nodes() {
            let Some((path, name, args)) = reference.function_call() else {
                continue;
            };
            let schema = match path {
                [] => None,
                [s] => Some(std::str::from_utf8(s.as_text())?),
                _ => continue,
            };
            let mut types = Vec::new();
            for arg in args {
                let Some((_, schema, ty, _)) = arg.named_cast() else {
                    break;
                };
                let Some(oid) = resolver.type_oid(schema, ty)? else {
                    break;
                };
                types.push(oid);
            }
            if types.len() != args.len() || !types.iter().any(|oid| self.0.contains_key(oid)) {
                continue;
            }
            let Some(function) = resolver.function_oid(schema, name, &types)? else {
                continue;
            };
            if resolver.procedure_language(function)?
                != sql_types::postgres::routines::PLPGSQL_LANGUAGE
            {
                continue;
            }
            for ty in types {
                if let Some(desc) = self.0.get_mut(&ty) {
                    desc.argument_of = Some(function);
                }
            }
        }
        Ok(())
    }

    pub(super) fn validate(
        &self,
        resolver: Resolver<'_, '_>,
        result: &[crate::SelectColumn],
    ) -> error::Result<()> {
        for (&oid, desc) in &self.0 {
            let current = resolver.composite_slots(oid)?;
            for (i, (old, new)) in desc.fields.iter().zip(&current).enumerate() {
                if let (Some((name, old)), Some((_, new))) = (old, new) {
                    if old.oid() != new.oid()
                        && result.iter().any(|c| {
                            c.name == name.as_bytes() && c.descriptor.sql_type.oid() == old.oid()
                        })
                    {
                        let mut error = Diagnostic::error(
                            SqlState::DATATYPE_MISMATCH,
                            format!("attribute {} has wrong type", i + 1),
                        );
                        error.detail = Some(format!(
                            "Table has type {}, but query expects {}.",
                            resolver.format_type(new.oid(), None)?,
                            resolver.format_type(old.oid(), None)?
                        ));
                        return Err(error.into());
                    }
                }
            }
            if let Err(error) = sql_spi::RecordLayouts::check(&desc.fields, &current) {
                let Some(function) = desc.argument_of else {
                    return Err(error);
                };
                let signature = resolver.object_name(Oid::REGPROCEDURE, function)?;
                return Err(super::spi::annotate(error, |report| {
                    report.context = Some(format!(
                        "PL/pgSQL function {signature} while storing call arguments into local variables"
                    ));
                }));
            }
            if current == desc.fields && desc.generation != resolver.composite_generation(oid)? {
                return Err(sql_error::datum_version_mismatch());
            }
        }
        Ok(())
    }

    pub(super) fn validate_live(&self, access: &Access<'_>) -> error::Result<()> {
        let Some(tx) = access.owner.filter(|_| !self.0.is_empty()) else {
            return Ok(());
        };
        let snapshot = access.instance.engine().catalog_snapshot(tx)?;
        self.validate(access.instance.catalog()?.resolver(&snapshot), &[])
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[derive(Default)]
pub(super) struct RoutineRecords {
    entries: BTreeMap<(Oid, Vec<u8>), RecordCasts>,
}

impl RoutineRecords {
    pub(super) fn bind(
        &mut self,
        oid: Oid,
        sql: &[u8],
        node: &parser::Node,
        resolver: Resolver<'_, '_>,
    ) -> error::Result<()> {
        let current = RecordCasts::capture(resolver, node, true)?;
        if current.is_empty() {
            return Ok(());
        }
        let key = (oid, sql.to_vec());
        if let Some(prior) = self.entries.get(&key) {
            if prior.0.keys().eq(current.0.keys()) {
                return prior.validate(resolver, &[]);
            }
        }
        if self.entries.len() >= 256 {
            self.entries.clear();
        }
        self.entries.insert(key, current);
        Ok(())
    }
}
