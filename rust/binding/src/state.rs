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

use crate::{catalog::CatalogSnapshot, ParameterFacts, ParameterInference, ParameterLookup, ProjectionTemplate};
use catalog_types::{RelationLookup, TableName};
use parser::Node;
use crate::catalog::FunctionCatalog;
use sql_types::postgres::routines::{RoutineCall, CallName, Cast, Routine};
use sql_types::{SqlType, Oid};

/// A simple query cannot contain placeholders. During Parse, absent
/// slots are inferred. During Bind the prepared identities are retained.
#[derive(Clone, Copy)]
pub enum Parameters<'a> {
    Simple,
    Prepared(&'a [Option<SqlType>]),
    /// Rebind under fresh catalog locks while keeping the input context of Parse.
    Bound(&'a [Option<SqlType>], &'a dyn crate::TemporalConverter),
}

impl<'a> Parameters<'a> {
    pub fn types(self) -> Option<&'a [Option<SqlType>]> {
        match self {
            Self::Simple => None,
            Self::Prepared(types) | Self::Bound(types, _) => Some(types),
        }
    }
}

/// One statement shares its resolver and parameter inference across all clauses.
pub struct Binder<'a> {
    temporal: Option<&'a dyn crate::TemporalConverter>,
    language_errors: Option<Box<dyn Fn(RoutineCall, &str, Oid) -> error::Error + 'a>>,
    index_routines: Option<Box<dyn Fn(Oid) -> error::Result<()> + 'a>>,
    resolver: ::catalog::Resolver<'a, 'a>,
    inference: ParameterInference,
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
    pub(crate) fn prepare_index_expression(&self, value: query::Expr) -> error::Result<query::Expr> {
        Ok(self.resolver.prepare_index_expression(value)?)
    }

    pub fn with_temporal_input(mut self, input: Option<&'a dyn crate::TemporalConverter>) -> Self {
        self.temporal = input;
        self
    }

    pub fn with_language_errors(mut self, f: impl Fn(RoutineCall, &str, Oid) -> error::Error + 'a) -> Self {
        self.language_errors = Some(Box::new(f));
        self
    }

    /// Decide whether an index can call a routine that needs a session. The
    /// binder rejects every such routine unless its caller supplies this check.
    pub fn with_index_routines(mut self, check: impl Fn(Oid) -> error::Result<()> + 'a) -> Self {
        self.index_routines = Some(Box::new(check));
        self
    }

    pub(crate) fn check_index_routine(&self, oid: Oid) -> error::Result<()> {
        self.index_routines.as_ref().map_or_else(|| Err(::catalog::Error::UnsupportedConstraint.into()), |check| check(oid))
    }

    pub fn simple(resolver: ::catalog::Resolver<'a, 'a>) -> Self {
        Self::new(resolver, Parameters::Simple)
    }

    pub fn new(resolver: ::catalog::Resolver<'a, 'a>, parameters: Parameters<'a>) -> Self {
        Self { resolver, parameters, temporal: None, language_errors: None, index_routines: None, inference: ParameterInference::default() }
    }
}

impl crate::catalog::Builtins for Binder<'_> {
    fn temporal_input(&self) -> Option<&dyn crate::TemporalConverter> {
        match self.parameters {
            Parameters::Bound(_, input) => Some(input),
            _ => self.temporal,
        }
    }

    fn grouping_constraint(&self, table: Oid, keys: &[query::CatalogColumnId]) -> error::Result<Option<Oid>> {
        use query::codec::Catalog;
        let relation = self.resolver.relation_by_oid(table)?;
        let numbers = relation.attributes.iter()
            .filter_map(|(&number, (id, _))| keys.contains(id).then_some(number))
            .collect::<Vec<_>>();
        Ok(self.resolver.grouping_constraint(table, &numbers)?)
    }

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
    fn registered_object(&self, ty: Oid, raw: &str) -> error::Result<Oid> {
        crate::overload::registered_object(self.resolver, ty, raw)
    }
    fn regclass_input(&self, text: &str) -> error::Result<Oid> {
        crate::catalog::regclass_input(self.resolver, text)
    }

    fn declaration(&self, oid: Oid) -> error::Result<SqlType> {
        Ok(self.resolver.function_type(oid)?)
    }

    fn range_type(&self, oid: Oid) -> error::Result<Option<sql_types::SqlType>> {
        Ok(self.resolver.range_type(oid)?)
    }

    fn is_base_definition(&self, oid: Oid) -> error::Result<bool> {
        Ok(self.resolver.is_base_definition(oid)?)
    }

    fn domain_type(&self, oid: Oid) -> error::Result<Option<sql_types::SqlType>> {
        Ok(self.resolver.domain_type(oid)?)
    }

    fn enum_input(&self, ty: &sql_types::SqlType, label: &str) -> error::Result<Oid> {
        crate::catalog::enum_input(self.resolver, ty, label)
    }

    fn call_type_oid(&self, schema: Option<&str>, name: &str) -> error::Result<Option<Oid>> {
        Ok(self.resolver.call_type_oid(schema, name)?)
    }

    fn type_oid(&self, schema: Option<&str>, name: &str) -> error::Result<Option<Oid>> {
        let oid = self.resolver.type_oid(schema, name)?;
        if let Some(id) = oid.filter(|id| !id.is_builtin()) {
            if self.resolver.type_definition(id)?.is_some_and(|ty| ty.typisdefined == 0) {
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::UNDEFINED_OBJECT,
                    format!(r#"type "{name}" is only a shell"#)).into());
            }
        }
        Ok(oid)
    }

    fn procedure_by_signature(&self, schema: Option<&str>, name: &str, args: &[Oid])
        -> error::Result<Option<Oid>> {
        Ok(self.resolver.function_oid(schema, name, args)?)
    }

    fn procedure_name_exists(&self, name: &str) -> error::Result<bool> {
        Ok(self.resolver.procedure_name_exists(name)?)
    }
    fn ordered_aggregate_kernel(&self, oid: Oid) -> error::Result<Option<Oid>> {
        Ok(self.resolver.ordered_aggregate_kernel(oid)?)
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

    fn int4_membership(&self, ty: Oid, comparison: Oid, negated: bool)
        -> error::Result<Option<(Oid, Oid)>> {
        Ok(self.resolver.int4_membership(ty, comparison, negated)?)
    }

    fn comparison_oid(&self, schema: Option<&str>, symbol: &str, left: Oid, right: Oid)
        -> error::Result<Option<Oid>> {
        Ok(self.resolver.operator_oid(schema, symbol, left, right)?)
    }

    fn operator_function(&self, schema: Option<&str>, symbol: &str,
        left: Oid, right: Oid,
    ) -> error::Result<Option<(Oid, query::Candidate)>> {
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
        self.language_errors.as_ref().map_or_else(sql_error::unsupported, |f| f(call, name, ty))
    }

    fn procedure_candidates(
        &self,
        schema: Option<&str>,
        name: &str,
        arity: usize,
    ) -> error::Result<Vec<::catalog::ProcedureCandidate>> {
        Ok(self.resolver.procedure_candidates(schema, name, arity)?)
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

impl FunctionCatalog for Binder<'_> {
    fn range_subtype(&self, oid: Oid) -> error::Result<Option<Oid>> {
        Ok(self.resolver.range_subtype(oid)?)
    }

    fn array_type_oid(&self, element: Oid) -> error::Result<Option<Oid>> {
        Ok(self.resolver.array_type_oid(element)?)
    }

    fn element_oid(&self, array: Oid) -> error::Result<Option<Oid>> {
        Ok(self.resolver.array_element_oid(array)?)
    }

    fn base_type_oid(&self, oid: Oid) -> error::Result<Oid> {
        Ok(self.resolver.base_type_oid(oid)?)
    }

    fn executable_array(&self, oid: Oid) -> error::Result<Option<SqlType>> {
        if oid == Oid::INVALID || oid.is_builtin() {
            return Ok(oid.array_element().map(|_| oid.sql_type()));
        }
        Ok(self.resolver.array_type(oid)?.filter(SqlType::supports_value))
    }

    type Error = error::Error;

    fn lookup_type(&self, name: &str) -> error::Result<Option<Oid>> {
        Ok(self.resolver.builtin_type(name)?)
    }

    fn inherits_row_type(&self, from: Oid, to: Oid) -> error::Result<bool> {
        Ok(self.resolver.inherits_row_type(from, to)?)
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

impl<T: StatementCatalog> CatalogSnapshot for T {
    fn identifier_names_equal(&self, left: &[u8], right: &[u8]) -> bool {
        left == right
    }

    fn builtins(&self) -> Option<&dyn crate::catalog::Builtins> {
        Some(self.binder())
    }

    fn read_tables(&self, names: &[TableName<'_>]) -> Vec<error::Result<RelationLookup>> {
        names.iter().map(|name| self.lookup_source(name)).collect()
    }
}

impl<T: StatementCatalog> ParameterFacts for T {
    fn parameter(&self, index: usize) -> ParameterLookup {
        let binder = self.binder();
        match binder.parameters.types() {
            None => ParameterLookup::Missing,
            Some(types) => ParameterLookup::Prepare(
                types
                    .get(index)
                    .cloned()
                    .flatten()
                    .or_else(|| binder.inference.get(index)),
            ),
        }
    }
    fn projection_template(&self, _: &Node) -> Option<ProjectionTemplate> {
        None
    }
}
