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
    resolver: Option<::catalog::Resolver<'a, 'a>>,
    lookup: RefCell<F>,
    inference: ParameterInference,
    pub(crate) needs_procedure_labels: std::cell::Cell<bool>,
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
            inference: ParameterInference::default(),
            needs_procedure_labels: Default::default(),
        }
    }
}

impl<F> binding::catalog::Builtins for Snapshot<'_, F> {
    fn parameter_inference(&self) -> &ParameterInference {
        &self.inference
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

    fn require_procedure_labels(&self) {
        self.needs_procedure_labels.set(true);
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
        let names = resolver.procedure_names()?;
        let mut counts = std::collections::HashMap::new();
        for (_, name) in &names {
            *counts.entry(name.as_str()).or_insert(0usize) += 1;
        }
        let mut labels = std::collections::BTreeMap::new();
        for (oid, name) in &names {
            let mut label = String::new();
            // PostgreSQL also has overloads on types outside the local seed.
            if counts[name.as_str()] > 1 || matches!(name.as_str(), "bool" | "lower" | "upper") {
                label.push_str("pg_catalog.");
            }
            let simple = name.as_bytes().first().is_some_and(|b| b.is_ascii_lowercase() || *b == b'_')
                && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
            if !simple || matches!(name.as_str(), "current_schema" | "char" | "varchar" | "numeric" | "substring") {
                label.push('"');
                label.push_str(&name.replace('"', "\"\""));
                label.push('"');
            } else {
                label.push_str(name);
            }
            labels.insert(*oid, label);
        }
        Ok(Self(labels))
    }
}

impl scalar::ProcedureLabels for ProcedureLabels {
    fn label(&self, oid: Oid) -> std::borrow::Cow<'_, str> {
        if oid == Oid::INVALID {
            return "-".into();
        }
        self.0.get(&oid).map_or_else(|| oid.to_string().into(), |name| name.as_str().into())
    }
}
