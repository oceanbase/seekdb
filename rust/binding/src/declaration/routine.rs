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

//! Exact routine references in declarations and CALL. An omitted signature
//! selects by name alone, while an explicit empty list means zero arguments.
use ::catalog::{Oid, Resolver, TableName};
use sql_error::{Diagnostic, SqlState};
use sql_types::{postgres::routines::RoutineTarget, SqlType};

pub struct RoutineSignature<'a> {
    pub name: TableName<'a>,
    pub target: RoutineTarget,
    pub args: Option<&'a [SqlType]>,
}

impl RoutineSignature<'_> {
    pub fn qualified_name(&self) -> String {
        if self.name.schema.is_empty() {
            self.name.table.to_owned()
        } else {
            format!("{}.{}", self.name.schema, self.name.table)
        }
    }

    fn types(&self, resolver: Resolver<'_, '_>) -> error::Result<String> {
        Ok(self
            .args
            .unwrap_or_default()
            .iter()
            .map(|ty| resolver.format_type(ty.oid(), None))
            .collect::<Result<Vec<_>, _>>()?
            .join(", "))
    }

    fn lookup(&self, resolver: Resolver<'_, '_>) -> error::Result<Option<Oid>> {
        let schema = (!self.name.schema.is_empty()).then_some(self.name.schema);
        if let Some(args) = self.args {
            return Ok(resolver.typed_function_oid(schema, self.name.table, args)?);
        }
        match resolver.procedure_oids(schema, self.name.table)?.as_slice() {
            [] => Ok(None),
            [oid] => Ok(Some(*oid)),
            _ => {
                let kind = self.target.label();
                let mut report = Diagnostic::error(
                    SqlState::AMBIGUOUS_FUNCTION,
                    format!(r#"{kind} name "{}" is not unique"#, self.qualified_name()),
                );
                report.hint = Some(format!("Specify the argument list to select the {kind} unambiguously."));
                Err(report.into())
            }
        }
    }

    fn required(&self, resolver: Resolver<'_, '_>) -> error::Result<Oid> {
        if let Some(oid) = self.lookup(resolver)? {
            return Ok(oid);
        }
        let kind = self.target.label();
        let qualified = self.qualified_name();
        let message = match self.args {
            None => format!(r#"could not find a {kind} named "{qualified}""#),
            Some([]) if self.target == RoutineTarget::Aggregate => format!("{kind} {qualified}(*) does not exist"),
            Some(_) => format!("{kind} {qualified}({}) does not exist", self.types(resolver)?),
        };
        Err(Diagnostic::error(SqlState::UNDEFINED_FUNCTION, message).into())
    }

    fn check(&self, resolver: Resolver<'_, '_>, oid: Oid) -> error::Result<Oid> {
        if self.target.accepts(resolver.routine_kind(oid)?) {
            return Ok(oid);
        }
        Err(Diagnostic::error(
            SqlState::WRONG_OBJECT_TYPE,
            format!("{}({}) is not a {}", self.qualified_name(), self.types(resolver)?, self.target.label()),
        )
        .into())
    }

    pub fn resolve(&self, resolver: Resolver<'_, '_>) -> error::Result<Oid> {
        self.check(resolver, self.required(resolver)?)
    }

    pub fn resolve_optional(&self, resolver: Resolver<'_, '_>) -> error::Result<Option<Oid>> {
        self.lookup(resolver)?.map(|oid| self.check(resolver, oid)).transpose()
    }

    /// Privilege targets allow FUNCTION to denote an aggregate too.
    pub fn resolve_grant(&self, resolver: Resolver<'_, '_>) -> error::Result<Oid> {
        let oid = self.required(resolver)?;
        if self.target.grants(resolver.routine_kind(oid)?) {
            return Ok(oid);
        }
        let kind = self.target.label();
        let name = resolver.object_name(Oid::REGPROCEDURE, oid)?;
        let article = if self.target == RoutineTarget::Aggregate { "an" } else { "a" };
        Err(Diagnostic::error(SqlState::WRONG_OBJECT_TYPE, format!("{name} is not {article} {kind}")).into())
    }
}
