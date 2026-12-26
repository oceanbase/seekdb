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

//! Column declarations, inline constraints, identity and serial options.

use catalog_types::change::{NotNullName, FIRST_USER_COLUMN_ID};
use catalog_types::column_history::{ColumnDefinition, ColumnKind};
use catalog_types::integer_defaults::{decode_integer, IntegerDefault};
use charset::TextCollation;
use parser::{
    ColumnGeneration, ColumnPosition, LiteralKind, Node, NodeKind,
    TypeName,
};

#[derive(Debug)]
pub(crate) enum ColumnError {
    IdentityType,
    IdentityOptions(error::Error),
    Unsupported,
    UnknownColumn,
    DuplicateColumn(Vec<u8>),
    MultiplePrimaryKeys,
    ConflictingAttributes,
    NotNullNames(String, String),
    NotNullInheritance { column: Vec<u8>, inline: bool },
    InvalidBoolean,
    TypeMismatch,
    IntegerDefault(catalog_types::integer_defaults::DecodeError),
}

#[cfg(test)]
fn bind_columns(elements: &[Node]) -> Result<Vec<ColumnDefinition>, ColumnError> {
    bind_columns_with_lobs(elements, false)
}

#[cfg(test)]
fn bind_columns_with_lobs<'a>(
    elements: impl IntoIterator<Item = &'a Node>, allow_lobs: bool,
) -> Result<Vec<ColumnDefinition>, ColumnError> {
    bind_columns_with_default(elements, allow_lobs, TextCollation::DEFAULT)
}

#[cfg(test)]
fn bind_columns_with_default<'a>(
    elements: impl IntoIterator<Item = &'a Node>,
    allow_lobs: bool,
    inherited: TextCollation,
) -> Result<Vec<ColumnDefinition>, ColumnError> {
    bind_column_definitions(
        &mut elements.into_iter(), allow_lobs, inherited, 1, false, None, Vec::new(), &mut std::iter::empty(),
    )
}

#[derive(Default)]
pub(crate) struct InlineConstraints<'a> {
    pub serials: Vec<usize>,
    pub generated: Vec<(&'a [u8], &'a parser::Node)>,
    pub checks: Vec<parser::CheckConstraintSyntax<'a>>,
    pub not_null: Vec<NotNullName>,
    pub foreign_keys: Vec<(usize, parser::ForeignKeySyntax<'a>)>,
    pub composite_primary: Vec<Vec<u8>>,
    pub primary_include: Vec<Vec<u8>>,
    pub primary: Option<&'a [u8]>,
    pub primary_timing: parser::ConstraintTiming,
    pub unique: Vec<(usize, Option<&'a [u8]>, bool, parser::ConstraintTiming)>,
}

pub(crate) fn bind_create_columns<'a>(
    elements: impl IntoIterator<Item = &'a Node>,
    allow_lobs: bool,
    constraints: &mut InlineConstraints<'a>,
) -> Result<Vec<ColumnDefinition>, ColumnError> {
    bind_column_definitions(
        &mut elements.into_iter(),
        allow_lobs,
        TextCollation::DEFAULT,
        1,
        true,
        Some(constraints),
        Vec::new(),
        &mut std::iter::empty(),
    )
}

pub(crate) fn bind_expanded_columns<'a>(
    elements: impl IntoIterator<Item = &'a Node>,
    constraints: &mut InlineConstraints<'a>,
    inherited: Vec<ColumnDefinition>,
    mut sources: impl Iterator<Item = Vec<ColumnDefinition>>,
) -> Result<Vec<ColumnDefinition>, ColumnError> {
    bind_column_definitions(
        &mut elements.into_iter(),
        true,
        TextCollation::DEFAULT,
        1,
        true,
        Some(constraints),
        inherited,
        &mut sources,
    )
}

pub(crate) fn bind_added_column(definition: &Node) -> Result<(ColumnDefinition, InlineConstraints<'_>), ColumnError> {
    let mut constraints = InlineConstraints::default();
    let mut columns = bind_create_columns([definition], true, &mut constraints)?;
    Ok((columns.pop().ok_or(ColumnError::Unsupported)?, constraints))
}

/// Parse the same declaration for CREATE, ADD COLUMN and ALTER TYPE.
/// Named types are resolved by the caller against its catalog snapshot.
pub(crate) fn bind_column_type(
    id: i64,
    name: &[u8],
    data_type: &Node,
    allow_lobs: bool,
    case_sensitive: bool,
) -> Result<ColumnDefinition, ColumnError> {
    let declared = binding::declaration::DeclaredType::parse(data_type, allow_lobs, case_sensitive)
        .ok_or(ColumnError::Unsupported)?;
    let kind = declared.kind;
    let mut definition = ColumnDefinition::for_create(id, name.to_vec(), kind, declared.size, 0, true);
    definition.sql_type = declared.sql_type;
    // Native LOBs do not opt into PostgreSQL tuple compression.
    if matches!(kind, ColumnKind::Text(..) | ColumnKind::Blob(_))
        && (!case_sensitive || parser::expression::type_syntax(data_type).name != TypeName::Text)
    {
        definition.storage_strategy = Some(catalog_types::column_history::StorageStrategy::Plain);
    }
    if kind == ColumnKind::PgTimestamp {
        let scale = declared.size.min(6) as i16;
        definition.storage.scale = scale;
        definition.storage.precision = 19 + scale;
    }
    Ok(definition)
}

fn inherit_column(
    local: &mut ColumnDefinition,
    parent: &ColumnDefinition,
    has_default: bool,
    generated: bool,
) -> Result<(), ColumnError> {
    // PostgreSQL text has no length modifier. A catalog copy can use a
    // larger physical LOB class than a freshly parsed declaration.
    if parent.data_type != local.data_type || parent.size != local.size {
        if !parent.sql_type.as_ref().zip(local.sql_type.as_ref()).is_some_and(|(a, b)|
            a.oid() == sql_types::Oid::TEXT && b.oid() == a.oid() && a.collation_oid() == b.collation_oid()) {
            return Err(ColumnError::ConflictingAttributes);
        }
        local.size = parent.size;
        local.data_type = parent.data_type;
        local.sql_type.clone_from(&parent.sql_type);
    }
    local.nullable &= parent.nullable;
    local.storage_strategy = parent.storage_strategy.or(local.storage_strategy);
    local.compression = parent.compression.or(local.compression);
    if !generated {
        local.storage.virtual_only = parent.storage.virtual_only;
    }
    if !has_default && parent.storage.has_current_default {
        local.storage.has_current_default = true;
        local.storage.current_default_is_expression = parent.storage.current_default_is_expression;
        local.storage.current_default.clone_from(&parent.storage.current_default);
    }
    Ok(())
}

fn bind_column_definitions<'a>(
    elements: &mut dyn Iterator<Item = &'a Node>,
    allow_lobs: bool,
    inherited: TextCollation,
    primary_keys: usize,
    case_sensitive: bool,
    mut constraints: Option<&mut InlineConstraints<'a>>,
    mut columns: Vec<ColumnDefinition>,
    sources: &mut dyn Iterator<Item = Vec<ColumnDefinition>>,
) -> Result<Vec<ColumnDefinition>, ColumnError> {
    let text_default = inherited;
    let inherited = columns.len();
    let mut local = std::collections::BTreeSet::new();
    let mut explicit_nullable = vec![false; inherited];
    let mut table_primary = None;
    for item in elements {
        if let Some(clause) = item.like_clause() {
            for mut def in sources.next().ok_or(ColumnError::Unsupported)? {
                let slot = columns.iter().position(|c| c.name == def.name).unwrap_or(columns.len());
                if slot < columns.len() && (slot >= inherited || !local.insert(slot)) {
                    return Err(ColumnError::DuplicateColumn(def.name));
                }
                def.id = FIRST_USER_COLUMN_ID + slot as i64;
                def.storage.id = def.id as u64;
                if slot < inherited {
                    let has_default = def.storage.has_current_default || def.identity.is_some();
                    inherit_column(&mut def, &columns[slot], has_default, clause.generated)?;
                    columns[slot] = def;
                    continue;
                }
                explicit_nullable.push(false);
                columns.push(def);
            }
            continue;
        }
        if let Some(key) = item.table_primary_key() {
            if let Some(output) = constraints.as_deref_mut() {
                output.primary = (!item.as_text().is_empty()).then(|| item.as_text());
                output.primary_timing = item.key_timing();
                output.primary_include = key.include.iter().map(|node| node.as_text().to_vec()).collect();
            }
            if table_primary.replace(key.names).is_some() {
                return Err(ColumnError::MultiplePrimaryKeys);
            }
            if key.hash || key.comment.is_some() {
                return Err(ColumnError::Unsupported);
            }
            continue;
        }
        let column = item.as_column_definition().ok_or(ColumnError::Unsupported)?;
        if column.position != ColumnPosition::None {
            return Err(ColumnError::Unsupported);
        }
        let [name] = parser::name_parts(column.name) else { return Err(ColumnError::Unsupported); };
        let name = name.as_text();
        if column.generation != ColumnGeneration::None {
            if !item.generated_always() {
                return Err(ColumnError::ConflictingAttributes);
            }
            let expr = item.generated_expression().ok_or(ColumnError::Unsupported)?;
            constraints.as_deref_mut().ok_or(ColumnError::Unsupported)?.generated.push((name, expr));
        }
        let slot = columns.iter().position(|column| catalog_types::name_matches(case_sensitive, &column.name, name))
            .unwrap_or(columns.len());
        if slot < columns.len() && (slot >= inherited || !local.insert(slot)) {
            return Err(ColumnError::DuplicateColumn(name.to_vec()));
        }
        let mut definition = bind_column_type(
            FIRST_USER_COLUMN_ID + slot as i64, name,
            column.data_type, allow_lobs, case_sensitive,
        )?;
        definition.storage.virtual_only = column.generation == ColumnGeneration::Virtual;
        let kind = definition.data_type;
        let size = definition.size;
        let mut key = false;
        let mut nullable = true;
        let mut allow_null = false;
        let mut no_inherit = None;
        let mut default = None;
        let mut autoincrement = false;
        for attribute in column.attributes {
            match attribute.kind() {
                // Resolve the storage preference after resolving the column type.
                NodeKind::PgStorage | NodeKind::PgCompression => {}
                NodeKind::ForeignKey => constraints.as_deref_mut().ok_or(ColumnError::Unsupported)?
                    .foreign_keys.push((slot, attribute.foreign_key().ok_or(ColumnError::Unsupported)?)),
                NodeKind::CheckConstraint => constraints
                    .as_deref_mut()
                    .ok_or(ColumnError::Unsupported)?
                    .checks
                    .push(
                        attribute
                            .check_constraint()
                            .ok_or(ColumnError::Unsupported)?,
                    ),
                NodeKind::NotNull if !allow_null => {
                    nullable = false;
                    let local = attribute.not_null_no_inherit();
                    if no_inherit.replace(local).is_some_and(|old| old != local) {
                        return Err(ColumnError::NotNullInheritance { column: name.to_vec(), inline: true });
                    }
                    if !attribute.as_text().is_empty() || attribute.not_null_no_inherit() {
                        let output = constraints.as_deref_mut().ok_or(ColumnError::Unsupported)?;
                        let constraint = std::str::from_utf8(attribute.as_text()).map_err(|_| ColumnError::Unsupported)?;
                        if let Some(existing) = output.not_null.iter_mut().find(|n| n.column == name) {
                            if existing.constraint.is_empty() {
                                constraint.clone_into(&mut existing.constraint);
                            } else if !constraint.is_empty() && existing.constraint != constraint {
                                return Err(ColumnError::NotNullNames(existing.constraint.clone(), constraint.into()));
                            }
                        } else {
                            output.not_null.push(NotNullName {
                                validated: true, no_inherit: local, column: name.to_vec(), constraint: constraint.into(),
                            });
                        }
                    }
                }
                NodeKind::Nullable if nullable => allow_null = true,
                NodeKind::ColumnPrimaryKey if !key => {
                    key = true;
                    if let Some(output) = constraints.as_deref_mut() {
                        output.primary_timing = attribute.key_timing();
                        output.primary = (!attribute.as_text().is_empty()).then(|| attribute.as_text());
                    }
                }
                NodeKind::ColumnPrimaryKey => return Err(ColumnError::MultiplePrimaryKeys),
                NodeKind::NotNull | NodeKind::Nullable =>
                    return Err(ColumnError::ConflictingAttributes),
                NodeKind::UniqueKey => {
                    let output = constraints.as_deref_mut().ok_or(ColumnError::Unsupported)?;
                    let name = (!attribute.as_text().is_empty()).then(|| attribute.as_text());
                    output.unique.push((slot, name, attribute.unique_nulls_not_distinct(), attribute.key_timing()));
                }
                NodeKind::SerialColumn => {
                    constraints.as_deref_mut().ok_or(ColumnError::Unsupported)?.serials.push(slot);
                }
                NodeKind::IdentityColumn => {
                    if constraints.is_none() || definition.identity.is_some() {
                        return Err(ColumnError::ConflictingAttributes);
                    }
                    definition.identity = Some(Box::new(bind_identity(attribute, kind)?));
                }
                NodeKind::AutoIncrement if !autoincrement => autoincrement = true,
                NodeKind::ColumnDefault if default.is_none() => {
                    // PostgreSQL defaults are bound after named types resolve against
                    // the statement snapshot. Still check for duplicate clauses here.
                    default = Some(if constraints.is_some() {
                        None
                    } else {
                        column_default(kind, size, attribute)?
                    });
                }
                NodeKind::ColumnDefault => return Err(ColumnError::ConflictingAttributes),
                // Like defaults, bind PostgreSQL collations after resolving the declared type.
                NodeKind::Collation if constraints.is_some() => (),
                NodeKind::Collation if matches!(kind, ColumnKind::Varchar(_) | ColumnKind::Char(_) | ColumnKind::Text(..))
                    && TextCollation::resolve(None, Some(attribute.as_text()), text_default).is_some() => {
                        let ty = definition.sql_type.as_ref().ok_or(ColumnError::Unsupported)?;
                        definition.sql_type = Some(ty.with_collation_oid(sql_types::Oid::C_COLLATION).ok_or(ColumnError::Unsupported)?);
                    }
                _ => return Err(ColumnError::Unsupported),
            }
        }

        let serial = constraints.as_deref().is_some_and(|c| c.serials.last() == Some(&slot));
        if no_inherit == Some(true) && (key || definition.identity.is_some() || serial) {
            return Err(ColumnError::NotNullInheritance { column: name.to_vec(), inline: true });
        }
        if definition.identity.is_some() || serial {
            if allow_null || default.is_some() || autoincrement || (serial && definition.identity.is_some()) {
                return Err(ColumnError::ConflictingAttributes);
            }
            nullable = false;
        }

        definition.key_position = i64::from(key);
        definition.nullable = nullable;
        definition.storage.autoincrement = autoincrement;
        let explicit_default = default.is_some();
        if let Some(bytes) = default.flatten() {
            definition.storage.has_current_default = true;
            definition.storage.has_original_default = true;
            definition.storage.current_default = bytes.clone();
            definition.storage.original_default = bytes;
        }
        if slot < inherited {
            inherit_column(&mut definition, &columns[slot], explicit_default,
                column.generation != ColumnGeneration::None)?;
            columns[slot] = definition;
            explicit_nullable[slot] = allow_null;
        } else {
            explicit_nullable.push(allow_null);
            columns.push(definition);
        }
    }
    if let Some(names) = table_primary {
        if columns.iter().any(|column| column.key_position != 0) {
            return Err(ColumnError::MultiplePrimaryKeys);
        }
        for name in names {
            let slot = columns.iter().position(|c| catalog_types::name_matches(case_sensitive, &c.name, name.as_text()))
                .ok_or(ColumnError::UnknownColumn)?;
            if constraints.as_ref().is_some_and(|c| c.not_null.iter().any(|n| n.column == columns[slot].name && n.no_inherit)) {
                return Err(ColumnError::NotNullInheritance { column: columns[slot].name.clone(), inline: false });
            }
            if names.len() == 1 && constraints.as_ref().is_none_or(|c| c.primary_include.is_empty()) {
                columns[slot].key_position = 1;
            } else {
                let keys = &mut constraints.as_deref_mut().ok_or(ColumnError::Unsupported)?.composite_primary;
                if keys.contains(&columns[slot].name) {
                    return Err(ColumnError::DuplicateColumn(columns[slot].name.clone()));
                }
                if explicit_nullable[slot] {
                    return Err(ColumnError::ConflictingAttributes);
                }
                columns[slot].nullable = false;
                keys.push(columns[slot].name.clone());
            }
        }
    }
    if columns.iter().filter(|column| column.key_position != 0).count() > primary_keys {
        return Err(if primary_keys == 0 { ColumnError::Unsupported } else { ColumnError::MultiplePrimaryKeys });
    }
    for (column, explicit_null) in columns.iter_mut().zip(explicit_nullable) {
        if column.storage.autoincrement && (column.key_position != 1 || column.storage.has_current_default) {
            return Err(ColumnError::Unsupported);
        }
        if column.key_position != 0 {
            if explicit_null {
                return Err(ColumnError::ConflictingAttributes);
            }
            if !column.data_type.supports_native_index_key() || constraints.as_ref().is_some_and(|c| !matches!(c.primary_timing, parser::ConstraintTiming::Immediate)) {
                if !case_sensitive {
                    return Err(ColumnError::Unsupported);
                }
                // Keep unresolved PostgreSQL types in the constraint until
                // CREATE has bound their types and selected the table key.
                column.key_position = 0;
                constraints.as_deref_mut().ok_or(ColumnError::Unsupported)?
                    .composite_primary.push(column.name.clone());
            }
            column.nullable = false;
        }
    }
    Ok(columns)
}

pub(crate) fn bind_identity(node: &Node, kind: ColumnKind) -> Result<catalog_types::column_history::Identity, ColumnError> {
    use catalog_types::column_history::Identity;
    if catalog_types::column_history::SequenceOptions::bounds(kind).is_none() {
        return Err(ColumnError::IdentityType);
    }
    let (always, options) = node.identity_definition().ok_or(ColumnError::Unsupported)?;
    Ok(Identity {
        always,
        sequence: catalog_types::Oid::INVALID,
        options: crate::sequence::changes(options)
            .and_then(|changes| changes.apply(kind, None).map_err(crate::sequence::invalid_options))
            .map_err(ColumnError::IdentityOptions)?,
    })
}

pub(crate) fn column_default(kind: ColumnKind, size: u32, attribute: &Node) -> Result<Option<Vec<u8>>, ColumnError> {
    use parser::DefaultForm;

    let syntax = parser::default_expression(attribute);
    let literal = syntax.node.literal().ok_or(ColumnError::Unsupported)?;
    if literal.kind == LiteralKind::Null && syntax.form == DefaultForm::Literal
        && matches!(kind, ColumnKind::Signed(_) | ColumnKind::Boolean)
    {
        return Ok(None);
    }
    if kind == ColumnKind::Boolean {
        let value = match (syntax.form, literal.kind) {
            (DefaultForm::Literal, LiteralKind::Boolean) => literal.integer != 0,
            (DefaultForm::Literal, LiteralKind::String) => std::str::from_utf8(literal.text)
                .ok().and_then(::sql_types::postgres::parse_boolean)
                .ok_or(ColumnError::InvalidBoolean)?,
            _ => return Err(ColumnError::TypeMismatch),
        };
        return Ok(Some(vec![if value { b'1' } else { b'0' }]));
    }
    if let ColumnKind::Varchar(rule) | ColumnKind::Char(rule) = kind {
        if syntax.form != DefaultForm::Literal || literal.kind != LiteralKind::String
            || !literal.charset.is_empty() || literal.concatenated
        {
            return Err(ColumnError::Unsupported);
        }
        let count = rule.charset().char_count(literal.text).map_err(|_| ColumnError::Unsupported)?;
        if count > size as usize {
            return Err(ColumnError::Unsupported);
        }
        return Ok(Some(literal.text.to_vec()));
    }
    let ColumnKind::Signed(width) = kind else {
        return Err(ColumnError::Unsupported);
    };
    let text = match (syntax.form, literal.kind) {
        (DefaultForm::Literal, LiteralKind::String)
            if literal.charset.is_empty() && !literal.concatenated =>
        {
            std::str::from_utf8(literal.text)
                .map_err(|_| ColumnError::Unsupported)?.trim_ascii().to_owned()
        }
        (DefaultForm::Literal | DefaultForm::Positive | DefaultForm::NegateValue
            | DefaultForm::MinimumInteger, LiteralKind::Integer | LiteralKind::Unsigned) =>
        {
            let value = if literal.kind == LiteralKind::Integer {
                i128::from(literal.integer as i64)
            } else {
                i128::from(literal.integer)
            };
            if matches!(syntax.form, DefaultForm::NegateValue | DefaultForm::MinimumInteger) {
                (-value).to_string()
            } else {
                value.to_string()
            }
        }
        _ => return Err(ColumnError::Unsupported),
    };
    // A quoted input is coerced immediately. An integer constant is
    // converted to its target width when the default is applied.
    let input_width = if literal.kind == LiteralKind::String {
        width
    } else {
        ::sql_types::IntegerWidth::I64
    };
    let IntegerDefault::Signed(value) = decode_integer(input_width, text.as_bytes())
        .map_err(ColumnError::IntegerDefault)? else {
            return Err(ColumnError::Unsupported);
        };
    Ok(Some(value.to_string().into_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    #[test]
    fn text_columns_inherit_or_override_the_declared_default() {
        let sql = b"CREATE TABLE words (id INT PRIMARY KEY, a VARCHAR(4), b CHAR(4) COLLATE C, c TEXT COLLATE C)";
        let parsed = parse(sql, SqlMode::default(), ParseMode::Sql, StackBounds { low: 0, high: usize::MAX }).unwrap();
        let table = parsed.root().create_table().expect("text table");
        let columns = bind_columns_with_default(table.elements, true, TextCollation::C).unwrap();
        assert!(matches!(columns[1].data_type, ColumnKind::Varchar(TextCollation::C)));
        assert!(matches!(columns[2].data_type, ColumnKind::Char(TextCollation::C)));
        assert!(matches!(columns[3].data_type, ColumnKind::Text(_, TextCollation::C)));
        use ::sql_types::postgres::Oid;
        let implicit = columns[1].sql_type.as_ref().unwrap();
        let explicit = columns[2].sql_type.as_ref().unwrap();
        assert_eq!((implicit.typmod(), implicit.collation_oid()), (8, Oid::DEFAULT_COLLATION));
        assert_eq!((explicit.typmod(), explicit.collation_oid()), (8, Oid::C_COLLATION));
    }

    #[test]
    fn fixed_text_default_distinguishes_empty_string_from_no_default() {
        let sql = b"CREATE TABLE labels (id INT PRIMARY KEY, c CHAR(120) DEFAULT '' NOT NULL, d CHAR(60))";
        let parsed = parse(sql, SqlMode::default(), ParseMode::Sql,
            StackBounds { low: 0, high: usize::MAX }).unwrap();
        let columns = bind_columns(parsed.root().create_table().unwrap().elements).unwrap();
        assert!(columns[1].data_type == ColumnKind::Char(TextCollation::DEFAULT));
        assert_eq!(columns[1].size, 120);
        assert!(columns[1].storage.has_current_default);
        assert!(columns[1].storage.current_default.is_empty());
        assert!(!columns[2].storage.has_current_default);
    }

    #[test]
    fn create_binds_integer_defaults_as_catalog_bytes() {
        let sql = b"CREATE TABLE sbtest1 (id INTEGER NOT NULL, k INTEGER DEFAULT '0' NOT NULL, n SMALLINT DEFAULT -128, PRIMARY KEY (id))";
        let parsed = parse(sql, SqlMode::default(), ParseMode::Sql,
            StackBounds { low: 0, high: usize::MAX }).unwrap();
        let columns = bind_columns(parsed.root().create_table().unwrap().elements).unwrap();
        assert!(!columns[0].storage.has_current_default);
        for (column, expected) in [(&columns[1], b"0".as_slice()), (&columns[2], b"-128".as_slice())] {
            assert!(column.storage.has_original_default);
            assert!(column.storage.has_current_default);
            assert_eq!(column.storage.original_default, expected);
            assert_eq!(column.storage.current_default, expected);
        }
    }

    #[test]
    fn integer_columns_require_matching_catalog_types() {
        use ::sql_types::Oid;
        for (name, oid) in [
            ("SMALLINT", Oid::INT2),
            ("INT", Oid::INT4),
            ("BIGINT", Oid::INT8),
            ("BOOLEAN", Oid::BOOL),
        ] {
            let sql = format!("CREATE TABLE t (id {name} PRIMARY KEY)");
            let parsed = parse(
                sql.as_bytes(),
                SqlMode::default(),
                ParseMode::Sql,
                StackBounds {
                    low: 0,
                    high: usize::MAX,
                },
            )
            .unwrap();
            let columns = bind_columns(parsed.root().create_table().unwrap().elements).unwrap();
            assert_eq!(
                columns[0].sql_type.as_ref().unwrap().oid(),
                oid,
                "{name}"
            );
        }
    }

    #[test]
    fn unsupported_column_types_never_acquire_a_substitute_oid() {
        for name in [
            "TINYINT",
            "MEDIUMINT",
            "TIMESTAMP",
            "TIMESTAMP(3)",
            "DATETIME(6)",
            "DATE",
            "TIME",
            "YEAR",
            "JSON",
            "BIT(7)",
        ] {
            let sql = format!("CREATE TABLE t (id INT PRIMARY KEY, x {name})");
            let parsed = parse(
                sql.as_bytes(),
                SqlMode::default(),
                ParseMode::Sql,
                StackBounds {
                    low: 0,
                    high: usize::MAX,
                },
            )
            .unwrap_or_else(|_| panic!("{sql}"));
            let result =
                bind_columns_with_lobs(parsed.root().create_table().unwrap().elements, true);
            assert!(matches!(result, Err(ColumnError::Unsupported)), "{name}");
        }
    }

    #[test]
    fn ordinary_create_binds_inline_and_table_primary_keys_in_declaration_order() {
        for sql in [
            b"CREATE TABLE ledger (memo VARCHAR(30) COLLATE C NULL, number INT PRIMARY KEY, raw VARCHAR(20), delta SMALLINT)".as_slice(),
            b"CREATE TABLE shipments (units SMALLINT, ref BIGINT, data VARCHAR(10), note VARCHAR(15), PRIMARY KEY(ref))".as_slice(),
        ] {
            let parsed = parse(sql, SqlMode::default(), ParseMode::Sql,
                StackBounds { low: 0, high: usize::MAX }).unwrap();
            let ddl = parsed.root().create_table().unwrap_or_else(|| {
                panic!("cannot admit table definition {}", String::from_utf8_lossy(sql))
            });
            let columns = bind_columns(ddl.elements)
                .unwrap_or_else(|_| panic!("cannot bind {}", String::from_utf8_lossy(sql)));
            assert_eq!(columns.len(), 4);
            assert!(columns[1].key_position == 1 && !columns[1].nullable);
        }
    }
}
