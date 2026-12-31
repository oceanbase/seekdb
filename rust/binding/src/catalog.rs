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

use ::sql_types::{postgres::Oid, SqlType};
use sql_types::postgres::routines::{CallName, Cast, Routine};
use sql_error::{Diagnostic, SqlState};

/// An error at the reference to a FROM item, whose position the binder owns.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub(crate) struct SourceReferenceError(pub(crate) Diagnostic);

/// Mark a modifying CTE with no output at the reference to its name.
pub fn missing_cte_returning(name: &[u8]) -> error::Error {
    SourceReferenceError(Diagnostic::error(
        SqlState::FEATURE_NOT_SUPPORTED,
        format!("WITH query \"{}\" does not have a RETURNING clause", String::from_utf8_lossy(name)),
    )).into()
}

/// Parse external array syntax before resolving each non-null element
/// through the same search path and snapshot as its scalar object identifier.
pub fn object_array_input(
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

/// The caller supplies the same snapshot used to bind the arguments.
pub trait FunctionCatalog {
    type Error;

    fn candidates(
        &self,
        name: CallName<'_>,
        inputs: &[Option<Oid>],
    ) -> Result<Vec<Routine>, Self::Error>;
    fn cast(&self, from: Oid, to: Oid) -> Result<Option<Cast>, Self::Error>;
    /// pg_type.typcategory and pg_type.typispreferred.
    fn preference(&self, oid: Oid) -> Result<(u8, bool), Self::Error>;
    fn lookup_type(&self, name: &str) -> Result<Option<Oid>, Self::Error>;
    fn inherits_row_type(&self, _from: Oid, _to: Oid) -> Result<bool, Self::Error> {
        Ok(false)
    }
    fn range_subtype(&self, oid: Oid) -> Result<Option<Oid>, Self::Error> {
        Ok(oid.as_builtin().and_then(|ty| ty.sql_type().range_subtype()))
    }
    /// Resolve both directions against the same snapshot as overload selection.
    /// Missing array support is distinct from a catalog lookup error.
    fn array_type_oid(&self, element: Oid) -> Result<Option<Oid>, Self::Error>;
    /// Constructors and built-in array routines require a local representation.
    fn executable_array(&self, oid: Oid) -> Result<Option<SqlType>, Self::Error>;
    fn element_oid(&self, array: Oid) -> Result<Option<Oid>, Self::Error>;
    fn base_type_oid(&self, oid: Oid) -> Result<Oid, Self::Error>;
}

/// Snapshot-scoped metadata. The binding layer owns candidate selection.
pub trait Builtins: FunctionCatalog<Error = error::Error> {
    fn temporal_input(&self) -> Option<&dyn crate::TemporalConverter> { None }
    fn grouping_constraint(&self, _table: Oid, _keys: &[query::CatalogColumnId]) -> error::Result<Option<Oid>> {
        Ok(None)
    }
    fn parameter_inference(&self) -> &crate::ParameterInference;
    fn current_schema(&self) -> error::Result<Option<&str>>;
    fn collation_oid(&self, name: &str) -> error::Result<Option<Oid>>;
    fn builtin_namespace(&self, schema: Option<&str>) -> error::Result<bool>;
    fn composite_fields(
        &self,
        oid: Oid,
    ) -> error::Result<Vec<(String, sql_types::SqlType)>>;
    fn registered_object(&self, _ty: Oid, _raw: &str) -> error::Result<Oid> {
        Err(sql_error::unsupported())
    }
    fn regclass_input(&self, text: &str) -> error::Result<Oid>;
    fn declaration(&self, oid: Oid) -> error::Result<sql_types::SqlType> {
        oid.as_builtin().map(Oid::sql_type).ok_or_else(sql_error::unsupported)
    }
    /// Resolve an array from its declared element, never from its storage type.
    fn array_of(&self, element: Oid) -> error::Result<SqlType> {
        let oid = self.array_type_oid(element)?.ok_or_else(sql_error::unsupported)?;
        self.executable_array(oid)?.ok_or_else(sql_error::unsupported)
    }

    fn is_array(&self, oid: Oid) -> error::Result<bool> {
        if oid.is_builtin() { return Ok(oid.is_true_array()); }
        Ok(self.element_oid(oid)?.is_some())
    }

    fn array_subquery_type(&self, input: &SqlType) -> error::Result<SqlType> {
        let oid = input.oid();
        if oid.is_builtin() && oid.category() == "S" && oid.array_type().is_none() {
            Ok(Oid::TEXT_ARRAY.sql_type())
        } else {
            self.array_constructor_type(input)
        }
    }

    /// ARRAY constructors add a dimension when the input already is an array.
    fn array_constructor_type(&self, input: &SqlType) -> error::Result<SqlType> {
        if self.is_array(input.oid())? {
            if input.is_opaque() { return Err(sql_error::unsupported()); }
            return Ok(if input.oid().is_builtin() { input.oid().sql_type() } else { input.clone() });
        }
        self.array_of(input.oid())
    }

    fn element_type(&self, array: &SqlType) -> error::Result<Option<SqlType>> {
        let Some(oid) = self.element_oid(array.oid())? else { return Ok(None) };
        if oid.is_builtin() {
            return SqlType::from_catalog(oid, array.typmod(), oid.default_collation())
                .map(Some).ok_or_else(sql_error::unsupported);
        }
        self.declaration(oid).map(Some)
    }
    fn range_type(&self, _oid: Oid) -> error::Result<Option<sql_types::SqlType>> {
        Ok(None)
    }
    fn is_base_definition(&self, _oid: Oid) -> error::Result<bool> { Ok(false) }
    fn domain_type(&self, _oid: Oid) -> error::Result<Option<sql_types::SqlType>> {
        Ok(None)
    }
    fn enum_input(&self, _ty: &sql_types::SqlType, _label: &str) -> error::Result<Oid> {
        Err(sql_error::unsupported())
    }
    fn type_oid(&self, schema: Option<&str>, name: &str) -> error::Result<Option<Oid>>;
    fn call_type_oid(&self, schema: Option<&str>, name: &str) -> error::Result<Option<Oid>> {
        self.type_oid(schema, name)
    }
    fn procedure_by_signature(&self, schema: Option<&str>, name: &str, args: &[Oid])
        -> error::Result<Option<Oid>>;
    fn ordered_aggregate_kernel(&self, oid: Oid) -> error::Result<Option<Oid>> {
        Ok(sql_types::postgres::builtins::procedure::ordered_set(oid).map(|_| oid))
    }
    fn procedure_oids(&self, schema: Option<&str>, name: &str) -> error::Result<Vec<Oid>>;
    fn procedure_name_exists(&self, name: &str) -> error::Result<bool>;
    fn cast_function(&self, oid: Oid) -> error::Result<std::sync::Arc<query::SqlFunction>>;
    fn type_label(&self, oid: Oid) -> error::Result<String>;
    fn int4_membership(&self, _ty: Oid, _comparison: Oid, _negated: bool)
        -> error::Result<Option<(Oid, Oid)>> { Ok(None) }
    fn comparison_oid(&self, _schema: Option<&str>, _symbol: &str, _left: Oid, _right: Oid)
        -> error::Result<Option<Oid>> { Ok(None) }
    fn operator_function(&self, schema: Option<&str>, symbol: &str,
        left: Oid, right: Oid,
    ) -> error::Result<Option<(Oid, query::Candidate)>>;
    fn require_execute(&self, oid: Oid) -> error::Result<()>;
    /// The language handler diagnoses pseudo-types left after SQL type resolution.
    fn unresolved_routine_argument(
        &self,
        _call: sql_types::postgres::routines::RoutineCall,
        _name: &str,
        _ty: Oid,
    ) -> error::Error {
        sql_error::unsupported()
    }
    fn procedure_candidates(
        &self,
        _schema: Option<&str>,
        _name: &str,
        _arity: usize,
    ) -> error::Result<Vec<::catalog::ProcedureCandidate>> {
        Ok(Vec::new())
    }
    fn function_candidates(
        &self,
        schema: Option<&str>,
        name: &str,
        args: &[Option<Oid>],
    ) -> error::Result<Vec<query::Candidate>>;
}

pub trait CatalogSnapshot {
    fn builtins(&self) -> Option<&dyn Builtins> { None }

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
    resolve_regclass(resolver, text, false)
}

/// A cast from a typed text expression accepts relation names only.
pub fn lookup_regclass(resolver: ::catalog::Resolver<'_, '_>, text: &str) -> error::Result<Oid> {
    resolve_regclass(resolver, text, true)
}

fn resolve_regclass(
    resolver: ::catalog::Resolver<'_, '_>,
    text: &str,
    check_schema: bool,
) -> error::Result<Oid> {
    let (schema, table) = parser::postgres_object_name(text).ok_or_else(sql_error::syntax)?;
    if let Some(relation) = resolver.relation(::catalog::TableName {
        schema: schema.as_deref().unwrap_or_default(),
        table: &table,
    })? {
        return Ok(relation.oid());
    }
    if let Some(schema) = schema.filter(|_| check_schema) {
        if resolver.namespace_oid(&schema)?.is_none() {
            return Err(::catalog::Error::MissingSchema(schema).into());
        }
    }
    Err(Diagnostic::error(
        SqlState::UNDEFINED_TABLE,
        format!(r#"relation "{text}" does not exist"#),
    ).into())
}

pub fn enum_input(
    resolver: ::catalog::Resolver<'_, '_>,
    ty: &sql_types::SqlType,
    label: &str,
) -> error::Result<Oid> {
    use sql_error::{Diagnostic, SqlState};
    let Some(member) = ty.enum_members().and_then(|values| values.oid(label)) else {
        let name = resolver.format_type(ty.oid(), None)?;
        return Err(Diagnostic::error(SqlState::INVALID_TEXT_REPRESENTATION,
            format!(r#"invalid input value for enum {name}: "{label}""#)).into());
    };
    if !resolver.enum_value_safe(ty.oid(), member)? {
        let name = resolver.format_type(ty.oid(), None)?;
        let mut report = Diagnostic::error(SqlState::UNSAFE_NEW_ENUM_VALUE_USAGE,
            format!(r#"unsafe use of new value "{label}" of enum type {name}"#));
        report.hint = Some("New enum values must be committed before they can be used.".into());
        return Err(report.into());
    }
    Ok(member)
}

/// Bind the same exposed view columns in queries, writes and rule definitions.
pub fn view_metadata(r: &::catalog::ResolvedRelation<'_, '_>) -> error::Result<catalog_types::Table> {
    let mut columns = Vec::new();
    for (slot, (name, logical)) in r.view_columns()?.into_iter().enumerate() {
        columns.push(catalog_types::Column {
            width: catalog_types::ColumnWidth::Default,
            id: slot as u64 + 1,
            name: name.into_bytes(),
            visibility: catalog_types::ColumnVisibility::Visible,
            not_null_for_read: false,
            auto_increment: false,
            generated: false,
            column_type: crate::column_type(logical, true)?,
        });
    }
    Ok(catalog_types::Table {
        id: r.oid(),
        schema: r.name().schema.as_bytes().to_vec(),
        version: r.revision()?,
        columns,
    })
}
