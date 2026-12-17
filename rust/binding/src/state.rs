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

use std::cell::RefCell;

use crate::{ParameterFacts, ParameterLookup, ProjectionTemplate, catalog::CatalogSnapshot};
use catalog_types::{RelationLookup, TableName};
use parser::Node;
use sql_types::postgres::routines::{CallName, CastRule, Routine};
use sql_types::{Oid, SqlType};

/// A simple query cannot contain placeholders. During Parse, absent
/// slots are inferred. During Bind the prepared identities are retained.
#[derive(Clone, Copy)]
pub enum Parameters<'a> {
    Simple,
    Prepared(&'a [Option<SqlType>]),
}

/// Catalog resolution and parameter inference for one statement.
pub struct Binder<'a> {
    resolver: Option<::catalog::Resolver<'a, 'a>>,
    // Set once per unknown parameter during Parse. Later occurrences
    // bind against the first use, even across projections and predicates.
    inferred: RefCell<std::collections::BTreeMap<usize, SqlType>>,
    parameters: Parameters<'a>,
}

/// Only queries have FROM sources. The SQL caller retains locks, column
/// privileges and planning handles for each occurrence of a relation.
pub trait StatementCatalog {
    fn binder(&self) -> &Binder<'_>;

    fn lookup_source(&self, name: &TableName<'_>) -> error::Result<RelationLookup>;
}

impl StatementCatalog for Binder<'_> {
    fn binder(&self) -> &Binder<'_> {
        self
    }

    fn lookup_source(&self, _: &TableName<'_>) -> error::Result<RelationLookup> {
        Err(sql_error::unsupported())
    }
}

impl<'a> Binder<'a> {
    pub fn simple(resolver: ::catalog::Resolver<'a, 'a>) -> Self {
        Self::new(Some(resolver), Parameters::Simple)
    }

    fn resolver(&self) -> error::Result<::catalog::Resolver<'a, 'a>> {
        self.resolver
            .ok_or_else(|| ::catalog::Error::InvalidCatalog.into())
    }

    pub fn new(resolver: Option<::catalog::Resolver<'a, 'a>>, parameters: Parameters<'a>) -> Self {
        Self {
            resolver,
            parameters,
            inferred: RefCell::default(),
        }
    }
}

impl crate::catalog::Builtins for Binder<'_> {
    fn infer_parameter(&self, slot: usize, ty: &SqlType) -> error::Result<()> {
        if self
            .inferred
            .borrow_mut()
            .entry(slot)
            .or_insert_with(|| ty.clone())
            != ty
        {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::AMBIGUOUS_PARAMETER,
                format!("inconsistent types deduced for parameter ${}", slot + 1),
            )
            .into());
        }
        Ok(())
    }

    fn builtin_namespace(&self, schema: Option<&str>) -> error::Result<bool> {
        Ok(self.resolver()?.builtin_namespace(schema)?)
    }

    fn current_schema(&self) -> error::Result<Option<&str>> {
        Ok(self.resolver()?.current_schema()?)
    }
    fn collation_oid(&self, name: &str) -> error::Result<Option<Oid>> {
        Ok(self.resolver()?.collation_oid(None, name)?)
    }
    fn composite_fields(
        &self,
        oid: sql_types::postgres::Oid,
    ) -> error::Result<Vec<(String, sql_types::SqlType)>> {
        Ok(self.resolver()?.composite_fields(oid)?)
    }
    fn regclass_input(&self, text: &str) -> error::Result<sql_types::postgres::Oid> {
        crate::catalog::regclass_input(self.resolver()?, text)
    }

    fn record_element(&self, array: Oid) -> error::Result<Option<Oid>> {
        let resolver = self.resolver()?;
        Ok(resolver
            .array_type(array)?
            .and_then(|ty| ty.record_element()))
    }

    fn array_type_oid(
        &self,
        element: sql_types::postgres::Oid,
    ) -> error::Result<Option<sql_types::postgres::Oid>> {
        Ok(self.resolver()?.array_type_oid(element)?)
    }

    fn domain_type(&self, oid: Oid) -> error::Result<Option<sql_types::SqlType>> {
        Ok(self.resolver()?.domain_type(oid)?)
    }

    fn enum_type(&self, oid: Oid) -> error::Result<sql_types::SqlType> {
        Ok(self.resolver()?.resolve_type(oid, -1, Oid::INVALID)?)
    }
    fn is_enum(&self, oid: sql_types::postgres::Oid) -> error::Result<bool> {
        Ok(self.resolver()?.is_enum(oid)?)
    }

    fn type_oid(
        &self,
        schema: Option<&str>,
        name: &str,
    ) -> error::Result<Option<sql_types::postgres::Oid>> {
        Ok(self.resolver()?.type_oid(schema, name)?)
    }

    fn procedure_by_signature(
        &self,
        schema: Option<&str>,
        name: &str,
        args: &[sql_types::postgres::Oid],
    ) -> error::Result<Option<sql_types::postgres::Oid>> {
        Ok(self.resolver()?.function_oid(schema, name, args)?)
    }

    fn procedure_oids(
        &self,
        schema: Option<&str>,
        name: &str,
    ) -> error::Result<Vec<sql_types::postgres::Oid>> {
        Ok(self.resolver()?.procedure_oids(schema, name)?)
    }

    fn lookup_type(&self, name: &str) -> error::Result<Option<Oid>> {
        Ok(self.resolver()?.builtin_type(name)?)
    }

    fn cast(&self, from: Oid, to: Oid) -> error::Result<Option<CastRule>> {
        Ok(self.resolver()?.cast(from, to)?)
    }

    fn cast_function(&self, oid: Oid) -> error::Result<std::sync::Arc<query::SqlFunction>> {
        Ok(self.resolver()?.cast_function(oid)?)
    }

    fn type_label(&self, oid: Oid) -> error::Result<String> {
        Ok(self.resolver()?.format_type(oid, None)?)
    }

    fn preference(&self, ty: Oid) -> error::Result<(u8, bool)> {
        Ok(self.resolver()?.type_preference(ty)?)
    }

    fn operator_function(
        &self,
        schema: Option<&str>,
        symbol: &str,
        left: sql_types::postgres::Oid,
        right: sql_types::postgres::Oid,
    ) -> error::Result<Option<std::sync::Arc<query::SqlFunction>>> {
        Ok(self
            .resolver()?
            .operator_function(schema, symbol, left, right)?)
    }

    fn require_execute(&self, oid: Oid) -> error::Result<()> {
        Ok(self.resolver()?.require_execute(oid)?)
    }
    fn function_candidates(
        &self,
        schema: Option<&str>,
        name: &str,
        args: &[Option<Oid>],
    ) -> error::Result<Vec<query::Candidate>> {
        Ok(self.resolver()?.function_candidates(schema, name, args)?)
    }
    fn candidates(&self, name: CallName<'_>, args: &[Option<Oid>]) -> error::Result<Vec<Routine>> {
        Ok(self.resolver()?.candidates(name, args)?)
    }
}

impl<T: StatementCatalog> CatalogSnapshot for T {
    fn identifier_names_equal(&self, left: &[u8], right: &[u8]) -> bool {
        if self.binder().resolver.is_some() {
            left == right
        } else {
            left.eq_ignore_ascii_case(right)
        }
    }

    fn builtins(&self) -> Option<&dyn crate::catalog::Builtins> {
        self.binder().resolver.map(|_| self.binder() as _)
    }

    fn resolve_comparison(
        &self,
        operator: ::sql_types::postgres::Comparison,
        operands: [Oid; 2],
    ) -> error::Result<::sql_types::postgres::Comparison> {
        match self.binder().resolver {
            Some(resolver) => Ok(resolver.comparison(operator, operands)?),
            // Standalone catalogs use the operator selected by the parser.
            None => Ok(operator),
        }
    }

    fn read_tables(&self, names: &[TableName<'_>]) -> Vec<error::Result<RelationLookup>> {
        names.iter().map(|name| self.lookup_source(name)).collect()
    }
}

impl<T: StatementCatalog> ParameterFacts for T {
    fn parameter(&self, index: usize) -> ParameterLookup {
        let binder = self.binder();
        match binder.parameters {
            Parameters::Simple => ParameterLookup::Missing,
            Parameters::Prepared(types) => ParameterLookup::Prepare(
                types
                    .get(index)
                    .cloned()
                    .flatten()
                    .or_else(|| binder.inferred.borrow().get(&index).cloned()),
            ),
        }
    }
    fn projection_template(&self, _: &Node) -> Option<ProjectionTemplate> {
        None
    }
}
