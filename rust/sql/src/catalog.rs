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

use binding::{catalog::CatalogSnapshot, ParameterFacts, ParameterInference, ParameterLookup, ProjectionTemplate};
use catalog_types::{RelationLookup, TableName};
use parser::Node;
use sql_function::resolve::FunctionCatalog;
use sql_types::postgres::routines::{CallName, Cast, Routine};
use sql_types::{SqlType, Oid};

/// A simple query cannot contain placeholders. During Parse, absent
/// slots are inferred. During Bind the prepared identities are retained.
#[derive(Clone, Copy)]
pub(crate) enum Parameters<'a> {
    Simple,
    Prepared(&'a [Option<SqlType>]),
}

pub(crate) struct Snapshot<'a, F> {
    languages: crate::LanguageRegistry,
    resolver: ::catalog::Resolver<'a, 'a>,
    lookup: RefCell<F>,
    inference: ParameterInference,
    parameters: Parameters<'a>,
}

impl<'a, F> Snapshot<'a, F> {
    pub(crate) fn with_languages(mut self, languages: crate::LanguageRegistry) -> Self {
        self.languages = languages;
        self
    }

    pub(crate) fn new(
        lookup: F,
        parameters: Parameters<'a>,
        resolver: ::catalog::Resolver<'a, 'a>,
    ) -> Self {
        Self {
            resolver,
            languages: Default::default(),
            lookup: RefCell::new(lookup),
            parameters,
            inference: ParameterInference::default(),
        }
    }
}

impl<F> binding::catalog::Builtins for Snapshot<'_, F> {
    fn parameter_inference(&self) -> &ParameterInference {
        &self.inference
    }

    fn builtin_namespace(&self, schema: Option<&str>) -> error::Result<bool> {
        Ok(self.resolver.builtin_namespace(schema)?)
    }

    fn current_schema(&self) -> error::Result<Option<&str>> {
        Ok(self.resolver.current_schema()?)
    }
    fn collation_oid(&self, name: &str) -> error::Result<Option<Oid>> {
        Ok(self.resolver.collation_oid(None, name)?)
    }
    fn composite_fields(
        &self,
        oid: Oid,
    ) -> error::Result<Vec<(String, sql_types::SqlType)>> {
        Ok(self.resolver
            .composite_fields(oid)?)
    }
    fn regclass_input(&self, text: &str) -> error::Result<Oid> {
        crate::relation_names::input(self.resolver, text)
    }

    fn declaration(&self, oid: Oid) -> error::Result<SqlType> {
        Ok(self.resolver.function_type(oid)?)
    }

    fn record_element(&self, array: Oid) -> error::Result<Option<Oid>> {
        let resolver = self.resolver;
        Ok(resolver.array_type(array)?.and_then(|ty| ty.record_element()))
    }

    fn array_type_oid(&self, element: Oid) -> error::Result<Option<Oid>> {
        Ok(self.resolver.array_type_oid(element)?)
    }

    fn domain_type(&self, oid: Oid) -> error::Result<Option<sql_types::SqlType>> {
        Ok(self.resolver.domain_type(oid)?)
    }

    fn enum_type(&self, oid: Oid) -> error::Result<sql_types::SqlType> {
        Ok(self.resolver.resolve_type(oid, -1, Oid::INVALID)?)
    }
    fn is_enum(&self, oid: Oid) -> error::Result<bool> {
        Ok(self.resolver.is_enum(oid)?)
    }

    fn type_oid(&self, schema: Option<&str>, name: &str) -> error::Result<Option<Oid>> {
        Ok(self.resolver.type_oid(schema, name)?)
    }

    fn procedure_by_signature(&self, schema: Option<&str>, name: &str, args: &[Oid])
        -> error::Result<Option<Oid>> {
        Ok(self.resolver.function_oid(schema, name, args)?)
    }

    fn procedure_name_exists(&self, name: &str) -> error::Result<bool> {
        Ok(self.resolver.procedure_name_exists(name)?)
    }

    fn procedure_oids(&self, schema: Option<&str>, name: &str) -> error::Result<Vec<Oid>> {
        Ok(self.resolver
            .procedure_oids(schema, name)?)
    }

    fn cast_function(&self, oid: Oid) -> error::Result<std::sync::Arc<query::SqlFunction>> {
        Ok(self.resolver.cast_function(oid)?)
    }

    fn type_label(&self, oid: Oid) -> error::Result<String> {
        Ok(self.resolver.format_type(oid, None)?)
    }

    fn operator_function(&self, schema: Option<&str>, symbol: &str,
        left: Oid, right: Oid,
    ) -> error::Result<Option<std::sync::Arc<query::SqlFunction>>> {
        Ok(self.resolver.operator_function(schema, symbol, left, right)?)
    }

    fn require_execute(&self, oid: Oid) -> error::Result<()> {
        Ok(self.resolver.require_execute(oid)?)
    }
    fn unresolved_routine_argument(
        &self,
        call: sql_types::postgres::routines::RoutineCall,
        name: &str,
        ty: Oid,
    ) -> error::Error {
        match self.languages.handler(call.language) {
            Ok(handler) => handler.unresolved_argument(name, ty),
            Err(error) => error,
        }
    }

    fn function_candidates(
        &self,
        schema: Option<&str>,
        name: &str,
        args: &[Option<Oid>],
    ) -> error::Result<Vec<query::Candidate>> {
        Ok(self.resolver.function_candidates(schema, name, args)?)
    }
}

impl<F> FunctionCatalog for Snapshot<'_, F> {
    type Error = error::Error;

    fn lookup_type(&self, name: &str) -> error::Result<Option<Oid>> {
        Ok(self.resolver.builtin_type(name)?)
    }

    fn cast(&self, from: Oid, to: Oid) -> error::Result<Option<Cast>> {
        Ok(self.resolver.cast(from, to)?)
    }

    fn range_subtype(&self, oid: Oid) -> error::Result<Option<Oid>> {
        Ok(self.resolver.range_subtype(oid)?)
    }

    fn preference(&self, ty: Oid) -> error::Result<(u8, bool)> {
        Ok(self.resolver.type_preference(ty)?)
    }

    fn candidates(&self, name: CallName<'_>, args: &[Option<Oid>]) -> error::Result<Vec<Routine>> {
        Ok(self.resolver.candidates(name, args)?)
    }
}

impl<F> CatalogSnapshot for Snapshot<'_, F>
where
    F: FnMut(&TableName<'_>) -> error::Result<RelationLookup>,
{
    fn identifier_names_equal(&self, left: &[u8], right: &[u8]) -> bool {
        left == right
    }

    fn builtins(&self) -> Option<&dyn binding::catalog::Builtins> {
        Some(self)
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
                    .or_else(|| self.inference.get(index)),
            ),
        }
    }
    fn projection_template(&self, _: &Node) -> Option<ProjectionTemplate> {
        None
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
