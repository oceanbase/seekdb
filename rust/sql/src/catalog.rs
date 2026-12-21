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
    Routine { name: &'a str, names: &'a [String], types: &'a [SqlType], result: &'a SqlType },
}

pub(crate) struct Snapshot<'a, F> {
    resolver: ::catalog::Resolver<'a, 'a>,
    lookup: RefCell<F>,
    inference: ParameterInference,
    parameters: Parameters<'a>,
}

impl<'a, F> Snapshot<'a, F> {
    pub(crate) fn new(
        lookup: F,
        parameters: Parameters<'a>,
        resolver: ::catalog::Resolver<'a, 'a>,
    ) -> Self {
        Self {
            resolver,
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
    fn routine_result(&self) -> Option<&SqlType> {
        let Parameters::Routine { result, .. } = self.parameters else { return None };
        Some(result)
    }

    fn routine_argument(&self, path: &[Node]) -> Option<query::BoundParameter> {
        let Parameters::Routine { name, names, types, .. } = self.parameters else { return None };
        let arg = match path {
            [arg] => arg,
            [qualifier, arg] if qualifier.as_text() == name.as_bytes() => arg,
            _ => return None,
        };
        let index = names.iter().position(|n| !n.is_empty() && n.as_bytes() == arg.as_text())?;
        Some(query::BoundParameter::Prepare { index, sql_type: Some(types.get(index)?.clone()) })
    }

    fn parameter(&self, index: usize) -> ParameterLookup {
        match self.parameters {
            Parameters::Simple => ParameterLookup::Missing,
            Parameters::Routine { types, .. } => types.get(index).cloned()
                .map_or(ParameterLookup::Undefined, |ty| ParameterLookup::Prepare(Some(ty))),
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
