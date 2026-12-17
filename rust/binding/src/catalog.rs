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

pub use catalog_types::{Column, ColumnVisibility, RelationLookup, Table, TableName, View};

use sql_error::{Diagnostic, SqlState};
use ::sql_types::postgres::{Oid, routines::{CallName, CastRule, Routine}};

/// Parse external array syntax before resolving each non-null element
/// through the same search path and snapshot as a scalar regclass.
pub fn regclass_array_input(
    text: &str,
    mut resolve: impl FnMut(&str) -> error::Result<Oid>,
) -> error::Result<String> {
    let mut array = sql_types::postgres::Array::parse(text, Oid::TEXT_ARRAY).ok_or_else(|| {
        sql_error::Diagnostic::error(sql_error::SqlState::INVALID_TEXT_REPRESENTATION,
            format!(r#"malformed array literal: "{text}""#))
    })?;
    for name in array.elements.iter_mut().flatten() {
        *name = resolve(name)?.0.to_string();
    }
    Ok(array.to_string())
}

/// Snapshot-scoped metadata. The binding layer owns candidate selection.
pub trait Builtins {
    fn infer_parameter(&self, slot: usize, ty: &sql_types::SqlType) -> error::Result<()>;
    fn current_schema(&self) -> error::Result<Option<&str>>;
    fn collation_oid(&self, name: &str) -> error::Result<Option<Oid>>;
    fn builtin_namespace(&self, schema: Option<&str>) -> error::Result<bool>;
    fn composite_fields(
        &self,
        oid: sql_types::postgres::Oid,
    ) -> error::Result<Vec<(String, sql_types::SqlType)>>;
    fn regclass_input(&self, text: &str) -> error::Result<sql_types::postgres::Oid>;
    fn record_element(&self, _array: Oid) -> error::Result<Option<Oid>> { Ok(None) }
    fn array_type_oid(&self, element: sql_types::postgres::Oid) -> error::Result<Option<sql_types::postgres::Oid>>;
    fn domain_type(&self, _oid: Oid) -> error::Result<Option<sql_types::SqlType>> {
        Ok(None)
    }
    fn enum_type(&self, _oid: Oid) -> error::Result<sql_types::SqlType> {
        Err(sql_error::unsupported())
    }
    fn is_enum(&self, _oid: sql_types::postgres::Oid) -> error::Result<bool> { Ok(false) }
    fn type_oid(&self, schema: Option<&str>, name: &str) -> error::Result<Option<sql_types::postgres::Oid>>;
    fn procedure_by_signature(&self, schema: Option<&str>, name: &str, args: &[sql_types::postgres::Oid])
        -> error::Result<Option<sql_types::postgres::Oid>>;
    fn procedure_oids(&self, schema: Option<&str>, name: &str) -> error::Result<Vec<sql_types::postgres::Oid>>;
    fn lookup_type(&self, name: &str) -> error::Result<Option<Oid>>;
    fn cast(&self, from: Oid, to: Oid) -> error::Result<Option<CastRule>>;
    fn cast_function(&self, oid: Oid) -> error::Result<std::sync::Arc<query::SqlFunction>>;
    fn type_label(&self, oid: Oid) -> error::Result<String>;
    fn preference(&self, ty: Oid) -> error::Result<(u8, bool)>;
    fn operator_function(&self, schema: Option<&str>, symbol: &str,
        left: sql_types::postgres::Oid, right: sql_types::postgres::Oid,
    ) -> error::Result<Option<std::sync::Arc<query::SqlFunction>>>;
    fn require_execute(&self, oid: Oid) -> error::Result<()>;
    fn function_candidates(
        &self,
        schema: Option<&str>,
        name: &str,
        args: &[Option<Oid>],
    ) -> error::Result<Vec<query::Candidate>>;
    fn candidates(&self, name: CallName<'_>, args: &[Option<Oid>]) -> error::Result<Vec<Routine>>;
}

pub trait CatalogSnapshot {
    fn builtins(&self) -> Option<&dyn Builtins> { None }

    /// Return the operation selected by the implementing procedure.
    fn resolve_comparison(
        &self,
        operator: crate::Comparison,
        operands: [Oid; 2],
    ) -> error::Result<crate::Comparison>;

    /// Returns one lookup in source order for each name.
    /// Every batch in the binding request uses the same snapshot.
    fn read_tables(&self, names: &[TableName<'_>]) -> Vec<error::Result<RelationLookup>>;

    /// Resolves names in a stored definition using only persistent catalog objects.
    fn read_view_tables(
        &self, names: &[TableName<'_>], _include_hidden_rowid: bool,
    ) -> Vec<error::Result<RelationLookup>> {
        names.iter().map(|_| Ok(RelationLookup::Unsupported)).collect()
    }

    /// Reads the base relations referenced by generated hybrid search SQL, including its heap rowid.
    fn read_hybrid_tables(&self, names: &[TableName<'_>]) -> Vec<error::Result<RelationLookup>> {
        self.read_tables(names)
    }

    /// Translates the source request against this snapshot. Unsupported inputs can use the host resolver.
    fn generate_hybrid_query(&self, _source: &parser::Node) -> Option<Vec<u8>> {
        None
    }

    fn identifier_names_equal(&self, left: &[u8], right: &[u8]) -> bool {
        left.eq_ignore_ascii_case(right)
    }

    fn charset_collation(&self, name: &[u8]) -> Option<charset::TextCollation> {
        Some(charset::CharacterSet::from_sql_name(name)?.default_collation())
    }

    fn fold_partition_name(&self, name: &[u8]) -> Vec<u8> {
        name.to_ascii_lowercase()
    }

    /// Resolves the named partition to physical leaf IDs from this catalog snapshot.
    fn read_partition_ids(&self, _table: catalog_types::Oid, _name: &[u8]) -> Option<Vec<u64>> {
        None
    }
}

/// Input of a regclass literal or protocol parameter accepts raw OIDs.
/// The SQL cast from a typed text expression only accepts relation names.
pub fn regclass_input(resolver: ::catalog::Resolver<'_, '_>, text: &str) -> error::Result<Oid> {
    let text = text.trim();
    if text == "-" {
        return Ok(Oid::INVALID);
    }
    if let Ok(number) = text.parse::<u32>() {
        return Ok(Oid(number));
    }
    lookup_regclass(resolver, text)?.ok_or_else(|| {
        Diagnostic::error(
            SqlState::UNDEFINED_TABLE,
            format!(r#"relation "{text}" does not exist"#),
        )
        .into()
    })
}

pub fn lookup_regclass(resolver: ::catalog::Resolver<'_, '_>, text: &str) -> error::Result<Option<Oid>> {
    let (schema, table) = parser::postgres_object_name(text).ok_or_else(sql_error::syntax)?;
    Ok(resolver
        .relation(::catalog::TableName {
            schema: schema.as_deref().unwrap_or_default(),
            table: &table,
        })?
        .map(|relation| relation.oid()))
}
