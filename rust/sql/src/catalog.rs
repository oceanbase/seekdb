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
use sql_types::postgres::routines::{CallName, Cast, Routine};
use sql_types::{SqlType, Oid};

/// A simple query cannot contain placeholders. During Parse, absent
/// slots are inferred. During Bind the prepared identities are retained.
#[derive(Clone, Copy)]
pub(crate) enum Parameters<'a> {
    Simple,
    Prepared(&'a [Option<SqlType>]),
}

pub(crate) fn btree_strategy(
    resolver: Option<::catalog::Resolver<'_, '_>>,
    operator: query::ComparisonOperator,
) -> error::Result<Option<query::Comparison>> {
    match (resolver, operator) {
        (Some(resolver), query::ComparisonOperator::Catalog(procedure)) => {
            let operator = procedure.operator.ok_or(::catalog::Error::InvalidCatalog)?;
            Ok(resolver.btree_strategy(operator, procedure.oid)?)
        }
        (None, query::ComparisonOperator::Native(operation)) => Ok(Some(operation)),
        _ => Ok(None),
    }
}

pub(crate) struct Snapshot<'a, F> {
    resolver: Option<::catalog::Resolver<'a, 'a>>,
    lookup: RefCell<F>,
    // Set once per unknown parameter during Parse. Later occurrences
    // bind against the first use, even across projections and predicates.
    inferred: RefCell<std::collections::BTreeMap<usize, SqlType>>,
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

impl<F> binding::catalog::Builtins for Snapshot<'_, F> {
    fn infer_parameter(&self, slot: usize, ty: &SqlType) -> error::Result<()> {
        if self.inferred.borrow_mut().entry(slot).or_insert_with(|| ty.clone()) != ty {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::AMBIGUOUS_PARAMETER,
                format!("inconsistent types deduced for parameter ${}", slot + 1),
            )
            .into());
        }
        Ok(())
    }

    fn current_schema(&self) -> error::Result<Option<&str>> {
        Ok(self.resolver.ok_or(::catalog::Error::InvalidCatalog)?.current_schema()?)
    }

    fn builtin_namespace(&self, schema: Option<&str>) -> error::Result<bool> {
        Ok(self.resolver.ok_or(::catalog::Error::InvalidCatalog)?.builtin_namespace(schema)?)
    }

    fn type_oid(&self, schema: Option<&str>, name: &str) -> error::Result<Option<Oid>> {
        Ok(self.resolver.ok_or(::catalog::Error::InvalidCatalog)?.type_oid(schema, name)?)
    }

    fn collation_oid(&self, name: &str) -> error::Result<Option<Oid>> {
        Ok(self.resolver.ok_or(::catalog::Error::InvalidCatalog)?.collation_oid(None, name)?)
    }

    fn procedure_oids(&self, name: &str) -> error::Result<Vec<Oid>> {
        Ok(self
            .resolver
            .ok_or(::catalog::Error::InvalidCatalog)?
            .procedure_oids(name)?)
    }

    fn lookup_type(&self, name: &str) -> error::Result<Option<Oid>> {
        Ok(self
            .resolver
            .ok_or(::catalog::Error::InvalidCatalog)?
            .builtin_type(name)?)
    }

    fn cast(&self, from: Oid, to: Oid) -> error::Result<Option<Cast>> {
        Ok(self
            .resolver
            .ok_or(::catalog::Error::InvalidCatalog)?
            .cast(from, to)?)
    }

    fn preference(&self, ty: Oid) -> error::Result<(u8, bool)> {
        Ok(self
            .resolver
            .ok_or(::catalog::Error::InvalidCatalog)?
            .type_preference(ty)?)
    }

    fn candidates(&self, name: CallName<'_>, args: &[Option<Oid>]) -> error::Result<Vec<Routine>> {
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
                    .cloned()
                    .flatten()
                    .or_else(|| self.inferred.borrow().get(&index).cloned()),
            ),
        }
    }
    fn projection_template(&self, _: &Node) -> Option<ProjectionTemplate> {
        None
    }
}
