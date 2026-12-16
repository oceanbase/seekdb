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

use binding::{catalog::CatalogSnapshot, ParameterFacts, ParameterLookup, ProjectionTemplate};
use catalog_types::{RelationLookup, TableName};
use parser::Node;

/// A simple query cannot contain placeholders. During Parse, absent
/// slots are inferred. During Bind the prepared identities are retained.
#[derive(Clone, Copy)]
pub(crate) enum Parameters<'a> {
    Simple,
    Prepared(&'a [Option<sql_types::postgres::TypeRef>]),
}

pub(crate) struct Snapshot<'a, F> {
    resolver: Option<::catalog::Resolver<'a, 'a>>,
    lookup: RefCell<F>,
    // Set once per unknown parameter during Parse. Later occurrences
    // bind against the first use, even across projections and predicates.
    inferred: RefCell<std::collections::BTreeMap<usize, Builtin>>,
    parameters: Parameters<'a>,
}

impl<'a, F> Snapshot<'a, F> {
    pub(crate) fn new(
        lookup: F,
        parameters: Parameters<'a>,
        resolver: Option<::catalog::Resolver<'a, 'a>>,
    ) -> Self {
        Self {
            resolver,
            lookup: RefCell::new(lookup),
            parameters,
            inferred: RefCell::default(),
        }
    }
}

use sql_types::postgres::{
    routines::{CallName, Coercion, Routine},
    Builtin,
};

impl<F> binding::catalog::Builtins for Snapshot<'_, F> {
    fn infer_parameter(&self, slot: usize, ty: Builtin) -> error::Result<()> {
        if *self.inferred.borrow_mut().entry(slot).or_insert(ty) != ty {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::AMBIGUOUS_PARAMETER,
                format!("inconsistent types deduced for parameter ${}", slot + 1),
            )
            .into());
        }
        Ok(())
    }

    fn builtin_namespace(&self, schema: Option<&str>) -> error::Result<bool> {
        Ok(self.resolver.ok_or(::catalog::Error::InvalidCatalog)?.builtin_namespace(schema)?)
    }

    fn composite_fields(
        &self,
        oid: sql_types::postgres::Oid,
    ) -> error::Result<Vec<(String, sql_types::postgres::TypeRef)>> {
        Ok(self
            .resolver
            .ok_or(::catalog::Error::InvalidCatalog)?
            .composite_fields(oid)?)
    }
    fn regclass_input(&self, text: &str) -> error::Result<sql_types::postgres::Oid> {
        crate::relation_names::input(self.resolver.ok_or(::catalog::Error::InvalidCatalog)?, text)
    }

    fn array_type_oid(&self, element: sql_types::postgres::Oid) -> error::Result<Option<sql_types::postgres::Oid>> {
        Ok(self.resolver.ok_or(::catalog::Error::InvalidCatalog)?.array_type_oid(element)?)
    }

    fn is_enum(&self, oid: sql_types::postgres::Oid) -> error::Result<bool> {
        Ok(self.resolver.ok_or(::catalog::Error::InvalidCatalog)?.is_enum(oid)?)
    }

    fn type_oid(&self, schema: Option<&str>, name: &str) -> error::Result<Option<sql_types::postgres::Oid>> {
        Ok(self.resolver.ok_or(::catalog::Error::InvalidCatalog)?.type_oid(schema, name)?)
    }

    fn procedure_by_signature(&self, schema: Option<&str>, name: &str, args: &[sql_types::postgres::Oid])
        -> error::Result<Option<sql_types::postgres::Oid>> {
        Ok(self.resolver.ok_or(::catalog::Error::InvalidCatalog)?.procedure_by_signature(schema, name, args)?)
    }

    fn procedure_oids(&self, schema: Option<&str>, name: &str) -> error::Result<Vec<sql_types::postgres::Oid>> {
        Ok(self
            .resolver
            .ok_or(::catalog::Error::InvalidCatalog)?
            .procedure_oids(schema, name)?)
    }

    fn lookup_type(&self, name: &str) -> error::Result<Option<Builtin>> {
        Ok(self
            .resolver
            .ok_or(::catalog::Error::InvalidCatalog)?
            .builtin_type(name)?)
    }

    fn cast(&self, from: Builtin, to: Builtin) -> error::Result<Option<Coercion>> {
        Ok(self
            .resolver
            .ok_or(::catalog::Error::InvalidCatalog)?
            .cast(from, to)?)
    }

    fn preference(&self, ty: Builtin) -> error::Result<(u8, bool)> {
        Ok(self
            .resolver
            .ok_or(::catalog::Error::InvalidCatalog)?
            .type_preference(ty)?)
    }

    fn operator_function(&self, schema: Option<&str>, symbol: &str,
        left: sql_types::postgres::Oid, right: sql_types::postgres::Oid,
    ) -> error::Result<Option<std::sync::Arc<query::SqlFunction>>> {
        Ok(self.resolver.ok_or(::catalog::Error::InvalidCatalog)?.operator_function(schema, symbol, left, right)?)
    }

    fn function_candidates(&self, schema: Option<&str>, name: &str, args: &[Option<Builtin>]) -> error::Result<Vec<query::Candidate>> {
        Ok(self.resolver.ok_or(::catalog::Error::InvalidCatalog)?.function_candidates(schema, name, args)?)
    }
    fn candidates(
        &self,
        name: CallName<'_>,
        args: &[Option<Builtin>],
    ) -> error::Result<Vec<Routine>> {
        Ok(self
            .resolver
            .ok_or(::catalog::Error::InvalidCatalog)?
            .candidates(name, args)?)
    }
}

impl<F> CatalogSnapshot for Snapshot<'_, F>
where
    F: FnMut(&TableName<'_>) -> error::Result<RelationLookup>,
{
    fn identifier_names_equal(&self, left: &[u8], right: &[u8]) -> bool {
        if self.resolver.is_some() { left == right } else { left.eq_ignore_ascii_case(right) }
    }

    fn builtins(&self) -> Option<&dyn binding::catalog::Builtins> {
        self.resolver.map(|_| self as _)
    }

    fn resolve_comparison(
        &self,
        operator: sql_types::postgres::Comparison,
        operands: [sql_types::postgres::Builtin; 2],
    ) -> error::Result<sql_types::postgres::Comparison> {
        match self.resolver {
            Some(resolver) => Ok(resolver.comparison(operator, operands)?),
            #[cfg(test)]
            None => Ok(operator),
            #[cfg(not(test))]
            None => Err(::catalog::Error::InvalidCatalog.into()),
        }
    }

    fn charset_collation(&self, name: &[u8]) -> Option<u16> {
        use sql_types::{column::BINARY_COLLATION, CharacterSet, TextCollation};

        let charset = CharacterSet::from_sql_name(name)?;
        Some(
            charset
                .default_collation()
                .map_or(BINARY_COLLATION, TextCollation::catalog_id),
        )
    }

    fn explicit_collation(&self, name: &[u8], source_collation: u16) -> Option<u16> {
        use sql_types::{column::BINARY_COLLATION, TextCollation};

        if source_collation == BINARY_COLLATION {
            return name
                .eq_ignore_ascii_case(b"binary")
                .then_some(BINARY_COLLATION);
        }

        // The native text collations currently described by the SQL type system all use utf8mb4.
        TextCollation::from_catalog_id(source_collation)?;
        TextCollation::from_sql_name(name).map(TextCollation::catalog_id)
    }

    fn read_tables(&self, names: &[TableName<'_>]) -> Vec<error::Result<RelationLookup>> {
        let mut lookup = self.lookup.borrow_mut();
        names.iter().map(&mut *lookup).collect()
    }
}

impl<F> ParameterFacts for Snapshot<'_, F> {
    fn parameter(&self, index: usize) -> ParameterLookup {
        match self.parameters {
            Parameters::Simple => ParameterLookup::Missing,
            Parameters::Prepared(types) => ParameterLookup::Prepare(
                types
                    .get(index)
                    .copied()
                    .flatten()
                    .or_else(|| self.inferred.borrow().get(&index).map(|ty| ty.type_ref())),
            ),
        }
    }
    fn projection_template(&self, _: &Node) -> Option<ProjectionTemplate> {
        None
    }
}
