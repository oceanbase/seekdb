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

//! The compiler reads a fixed catalog snapshot. Procedural statements must
//! see DDL and search-path changes made by earlier statements of the call.
use super::*;
use catalog::Resolver;
use sql_spi::{ColumnType, Slot, Types};

// The statement's routine entry already guards the catalog generation,
// caller role and absence of a temporary namespace. Record settings only
// if the compiler asks for an unqualified name.
#[derive(Default)]
pub(super) struct TypeNames {
    settings: OnceCell<variables::PlanSettings>,
    entries: RefCell<Vec<(Box<str>, Oid)>>,
}

pub(in crate::session::ddl) struct Schema<'a, 'b> {
    source: Source<'a, 'b>,
    names: Option<(&'b TypeNames, &'b variables::SessionSettings)>,
}

enum Source<'a, 'b> {
    Resolved(Resolver<'a, 'b>),
    Routine(&'a Access<'a>, catalog::SearchPath<'b>),
}

impl<'a, 'b> Schema<'a, 'b> {
    pub(in crate::session::ddl) fn new(resolver: Resolver<'a, 'b>) -> Self {
        Self { source: Source::Resolved(resolver), names: None }
    }

    // A bound program may only need cached type names. Capture the entry
    // path now, but construct a resolver only for a catalog lookup.
    pub(super) fn for_routine(
        access: &'a Access<'a>,
        path: catalog::SearchPath<'b>,
        names: &'b TypeNames,
        settings: &'b variables::SessionSettings,
    ) -> Self {
        Self { source: Source::Routine(access, path), names: Some((names, settings)) }
    }

    fn resolver(&self) -> error::Result<Resolver<'a, 'b>> {
        match self.source {
            Source::Resolved(resolver) => Ok(resolver),
            Source::Routine(access, path) => access.resolver_for(path),
        }
    }
}

trait Lookup {
    fn lookup<T>(&self, f: impl FnOnce(Resolver<'_, '_>) -> error::Result<T>) -> error::Result<T>;

    fn named_type(&self, schema: Option<&str>, name: &str) -> error::Result<Option<Oid>> {
        self.lookup(|r| Ok(r.type_oid(schema, name)?))
    }
}

impl Lookup for Schema<'_, '_> {
    fn lookup<T>(&self, f: impl FnOnce(Resolver<'_, '_>) -> error::Result<T>) -> error::Result<T> {
        f(self.resolver()?)
    }

    fn named_type(&self, schema: Option<&str>, name: &str) -> error::Result<Option<Oid>> {
        let Some((names, _)) = self.names.filter(|(names, settings)| {
            schema.is_none()
                && names.settings.get_or_init(|| settings.plan_settings()).matches(settings)
        }) else {
            return Ok(self.resolver()?.type_oid(schema, name)?);
        };
        if let Some((_, oid)) = names.entries.borrow().iter().find(|(n, _)| n.as_ref() == name) {
            return Ok(Some(*oid));
        }
        // Release the borrow before catalog and privilege checks.
        let oid = self.resolver()?.type_oid(schema, name)?;
        if let Some(id) = oid.filter(|id| id.is_builtin()) {
            let mut entries = names.entries.borrow_mut();
            if entries.len() < 16 && name.len() <= 63 {
                entries.push((name.into(), id));
            }
        }
        Ok(oid)
    }
}

impl Lookup for Invocation<'_, '_> {
    fn lookup<T>(&self, f: impl FnOnce(Resolver<'_, '_>) -> error::Result<T>) -> error::Result<T> {
        f(self.environment().access()?.resolver()?)
    }
}

// Both kinds of lookup expose exactly the same type rules.
macro_rules! implement_types {
    ($provider:ty) => {
        impl Types for $provider {
            fn input(&self, text: String, ty: Oid, typmod: i32) -> error::Result<ScalarValue> {
                // Composite output spells these identifiers as names.
                // Resolve them against the same catalog as the PL expression.
                match ty {
                    Oid::REGCLASS => self.lookup(|r| {
                        let oid = binding::catalog::regclass_input(r, &text)?;
                        Ok(ScalarValue::bigint(oid.into()))
                    }),
                    Oid::REGTYPE => self.lookup(|r| {
                        let binder = binding::state::Binder::simple(r);
                        let oid = binding::regtype_input(&binder, &text)?;
                        Ok(ScalarValue::bigint(oid.into()))
                    }),
                    _ => Ok(physical_expr::postgres_input(text, ty, typmod)?),
                }
            }
            fn output(&self, value: &ScalarValue, ty: Oid) -> error::Result<String> {
                if matches!(
                    ty,
                    Oid::REGCLASS | Oid::REGTYPE | Oid::REGROLE | Oid::REGNAMESPACE
                        | Oid::REGPROC | Oid::REGPROCEDURE | Oid::REGOPERATOR | Oid::REGOPER | Oid::REGCOLLATION | Oid::REGDATABASE | Oid::REGDICTIONARY
                ) {
                    if let Some(id) = value.as_i64().map_err(physical_expr::Error::from)? {
                        let oid = Oid(id.try_into().map_err(|_| sql_error::invalid_row())?);
                        return self.lookup(|r| Ok(r.object_name(ty, oid)?));
                    }
                }
                Ok(physical_expr::postgres_text(value, ty)?)
            }
            fn diagnostic_value(&self, value: &ScalarValue, ty: Oid) -> error::Result<String> {
                Ok(physical_expr::diagnostic_value(value, ty)?)
            }
            fn record(
                &self,
                values: Vec<ScalarValue>,
                types: &[SqlType],
            ) -> error::Result<ScalarValue> {
                Ok(physical_expr::record::construct(values, types)?)
            }
        }
        impl sql_spi::TypeCatalog for $provider {
            fn declared_type(&self, spelling: &str) -> error::Result<SqlType> {
                self.lookup(|resolver| {
                    let catalog = binding::state::Binder::simple(resolver);
                    let (oid, modifier) = binding::input_type(&catalog, spelling)?;
                    Ok(resolver.resolve_type(oid, modifier, oid.default_collation())?)
                })
            }
            fn type_oid(&self, schema: Option<&str>, name: &str) -> error::Result<Option<Oid>> {
                self.named_type(schema, name)
            }
            fn namespace_oid(&self, name: &str) -> error::Result<Option<Oid>> {
                self.lookup(|r| Ok(r.namespace_oid(name)?))
            }
            fn composite_fields(&self, oid: Oid) -> error::Result<Vec<(String, SqlType)>> {
                self.lookup(|r| Ok(r.composite_fields(oid)?))
            }
            fn composite_slots(&self, oid: Oid) -> error::Result<Vec<Slot>> {
                self.lookup(|r| Ok(r.composite_slots(oid)?))
            }
            fn function_type(&self, oid: Oid) -> error::Result<SqlType> {
                self.lookup(|r| Ok(r.function_type(oid)?))
            }
            fn resolve_type(
                &self,
                oid: Oid,
                typmod: i32,
                collation: Oid,
            ) -> error::Result<SqlType> {
                self.lookup(|r| Ok(r.resolve_type(oid, typmod, collation)?))
            }
            fn format_type(&self, oid: Oid, typmod: Option<i32>) -> error::Result<String> {
                self.lookup(|r| Ok(r.format_type(oid, typmod)?))
            }
            fn range_subtype(&self, oid: Oid) -> error::Result<Option<Oid>> {
                self.lookup(|r| Ok(r.range_subtype(oid)?))
            }
            fn array_type(&self, oid: Oid) -> error::Result<Option<SqlType>> {
                self.lookup(|r| Ok(r.array_type(oid)?))
            }
            fn array_type_oid(&self, oid: Oid) -> error::Result<Option<Oid>> {
                self.lookup(|r| Ok(r.array_type_oid(oid)?))
            }
            fn domain_type(&self, oid: Oid) -> error::Result<Option<SqlType>> {
                self.lookup(|r| Ok(r.domain_type(oid)?))
            }

            fn is_composite(&self, oid: Oid) -> error::Result<bool> {
                self.lookup(|r| Ok(r.type_definition(oid)?.is_some_and(|ty| ty.typtype == "c")))
            }
            fn assignment_cast(&self, from: Oid, to: Oid) -> error::Result<bool> {
                self.lookup(|r| {
                    Ok(r.cast(from, to)?.is_some_and(|cast| {
                        cast.context <= sql_types::postgres::routines::Coercion::Assignment
                    }))
                })
            }
            fn column_type(
                &self,
                schema: &str,
                table: &str,
                column: &str,
            ) -> error::Result<ColumnType> {
                self.lookup(|r| {
                    let Some(relation) = r.relation(catalog::TableName { schema, table })? else {
                        return Ok(ColumnType::MissingTable);
                    };
                    if !relation.is_view() && !relation.is_index() && !relation.is_composite() {
                        let system = match column {
                            catalog::TABLE_OID_NAME => Some(Oid::OID),
                            "ctid" => Some(Oid::TID),
                            "xmin" | "xmax" => Some(Oid::XID),
                            "cmin" | "cmax" => Some(Oid::CID),
                            _ => None,
                        };
                        if let Some(oid) = system {
                            return Ok(ColumnType::System(oid));
                        }
                    }
                    let fields = match r.type_oid(Some(relation.name().schema), table)? {
                        Some(oid) => r.composite_fields(oid)?,
                        None => relation.view_columns()?,
                    };
                    Ok(fields
                        .into_iter()
                        .find(|(name, _)| name == column)
                        .map_or(ColumnType::MissingColumn, |(_, ty)| ColumnType::User(ty)))
                })
            }
        }
    };
}
implement_types!(Schema<'_, '_>);
implement_types!(Invocation<'_, '_>);
