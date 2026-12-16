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

//! Bind the table and index syntax accepted by the native SQL service.

use parser::{ColumnGeneration, ColumnPosition, DatabaseOption, IndexKind, IndexMethod, LiteralKind, Node, NodeKind, TypeName};
use sql_types::{declaration::IntegerDeclarationInput, BinaryStringType, CharacterType, FractionalSecondsPrecision, IntegerType, LobKind, TemporalDeclaration};
use catalog_types::change::{NotNullName, FIRST_USER_COLUMN_ID};
use catalog_types::column_history::{ColumnDefinition, ColumnKind};
use catalog_types::integer_defaults::{decode_integer, IntegerDefault};

#[derive(Debug)]
pub enum ColumnError {
    IdentityType,
    IdentityOptions,
    Unsupported,
    UnknownColumn,
    DuplicateColumn,
    MultiplePrimaryKeys,
    ConflictingAttributes,
    InvalidBoolean,
    TypeMismatch,
    IntegerDefault(catalog_types::integer_defaults::DecodeError),
}

pub struct CreateIndex<'a> {
    pub predicate: Option<&'a Node>,
    pub keys: Vec<parser::IndexColumnSyntax<'a>>,
    pub schema: Option<&'a [u8]>,
    pub table: &'a [u8],
    pub name: Option<&'a [u8]>,
    pub column: Vec<u8>,
    pub unique: bool,
    pub if_not_exists: bool,
}

pub fn create_index(node: &Node) -> Option<CreateIndex<'_>> {
    let index = node.create_index()?;
    let keys: Vec<_> = index.columns().collect();
    let key_name = keys.first()?.plain_name.unwrap_or_default();
    if !matches!(index.kind, IndexKind::Normal | IndexKind::Unique)
        || index.method != IndexMethod::Default || index.partition.is_some()
        || !index.hints.is_empty() || !index.options().is_empty() || index.name.as_ref().is_some_and(|name| name.schema.is_some())
        || keys.iter().any(|k|k.prefix.is_some() || k.explicit_direction)
    {
        return None;
    }
    Some(CreateIndex {
        predicate: index.predicate,
        schema: index.table.schema.map(Node::as_text),
        table: index.table.table.as_text(),
        name: index.name.map(|n| n.table.as_text()),
        column: key_name.to_vec(),
        keys,
        unique: index.kind == IndexKind::Unique,
        if_not_exists: index.if_not_exists,
    })
}

pub struct CreateTable<'a> {
    pub syntax: parser::CreateTableSyntax<'a>,
    pub ignored_engines: Vec<&'a [u8]>,
}

pub enum CreateTableError {
    Unsupported,
    InvalidEngine,
}

pub fn create_table(node: &Node) -> Result<CreateTable<'_>, CreateTableError> {
    let syntax = node.create_table().ok_or(CreateTableError::Unsupported)?;
    let ignored_engines = validate_table_options(&syntax)?;
    Ok(CreateTable { syntax, ignored_engines })
}

fn validate_table_options<'a>(
    ddl: &parser::CreateTableSyntax<'a>,
) -> Result<Vec<&'a [u8]>, CreateTableError> {
    if ddl
            .partition
            .is_some_and(|p| p.pg_partition_key().is_none())
        || ddl.query.is_some()
        || !ddl.hints.is_empty()
    {
        return Err(CreateTableError::Unsupported);
    }
    let mut ignored_engines = Vec::new();
    for option in ddl.options {
        if let Some(engine) = option.table_option_engine() {
            let name = engine.as_text();
            if !name.eq_ignore_ascii_case(b"InnoDB") && !name.eq_ignore_ascii_case(b"MyISAM") {
                return Err(CreateTableError::InvalidEngine);
            }
            ignored_engines.push(name);
        } else if !matches!(option.table_encoding_option(),
            Some(DatabaseOption::Charset(name)) if name.as_text().eq_ignore_ascii_case(b"utf8mb4"))
            && !matches!(option.table_encoding_option(),
                Some(DatabaseOption::Collation(name)) if native_collation(name.as_text()))
        {
            return Err(CreateTableError::Unsupported);
        }
    }
    Ok(ignored_engines)
}

pub fn bind_columns(elements: &[Node]) -> Result<Vec<ColumnDefinition>, ColumnError> {
    bind_column_elements(elements)
}

pub fn bind_column_elements<'a>(elements: impl IntoIterator<Item = &'a Node>) -> Result<Vec<ColumnDefinition>, ColumnError> {
    bind_columns_with_lobs(elements, false)
}

pub fn bind_columns_with_lobs<'a>(
    elements: impl IntoIterator<Item = &'a Node>, allow_lobs: bool,
) -> Result<Vec<ColumnDefinition>, ColumnError> {
    bind_column_definitions(elements, allow_lobs, 1, false, None, Vec::new(), std::iter::empty())
}

#[derive(Default)]
pub struct InlineConstraints<'a> {
    pub serials: Vec<usize>,
    pub generated: Vec<(&'a [u8], &'a parser::Node)>,
    pub checks: Vec<parser::CheckConstraintSyntax<'a>>,
    pub not_null: Vec<NotNullName>,
    pub foreign_keys: Vec<(usize, parser::ForeignKeySyntax<'a>)>,
    pub composite_primary: Vec<Vec<u8>>,
    pub primary: Option<&'a [u8]>,
    pub unique: Vec<(usize, Option<&'a [u8]>)>,
}

pub fn bind_create_columns<'a>(
    elements: impl IntoIterator<Item = &'a Node>, allow_lobs: bool, constraints: &mut InlineConstraints<'a>,
) -> Result<Vec<ColumnDefinition>, ColumnError> {
    bind_column_definitions(elements, allow_lobs, 1, true, Some(constraints), Vec::new(), std::iter::empty())
}

pub fn bind_expanded_columns<'a>(
    elements: impl IntoIterator<Item = &'a Node>,
    constraints: &mut InlineConstraints<'a>,
    inherited: Vec<ColumnDefinition>,
    sources: impl Iterator<Item = Vec<ColumnDefinition>>,
) -> Result<Vec<ColumnDefinition>, ColumnError> {
    bind_column_definitions(elements, true, 1, true, Some(constraints), inherited, sources)
}

pub fn bind_added_column(definition: &Node) -> Result<(ColumnDefinition, InlineConstraints<'_>), ColumnError> {
    let mut constraints = InlineConstraints::default();
    let mut columns = bind_create_columns([definition], true, &mut constraints)?;
    Ok((columns.pop().ok_or(ColumnError::Unsupported)?, constraints))
}

/// Parse the same declaration for CREATE, ADD COLUMN and ALTER TYPE.
/// Named types are resolved by the caller against its catalog snapshot.
pub fn bind_column_type(
    id: i64,
    name: &[u8],
    data_type: &Node,
    allow_lobs: bool,
    case_sensitive: bool,
) -> Result<ColumnDefinition, ColumnError> {
    let syntax = parser::expression::type_syntax(data_type);
    if case_sensitive && syntax.name == TypeName::Decimal && !syntax.is_unsigned && !syntax.zerofill {
        let builtin = sql_types::postgres::Builtin::Numeric;
        let (kind, size) = ColumnKind::catalog_scalar(builtin).ok_or(ColumnError::Unsupported)?;
        let mut column = ColumnDefinition::for_create(id, name.to_vec(), kind, size, 0, true);
        if syntax.has_precision {
            let scale = if syntax.has_scale { syntax.scale } else { 0 };
            if syntax.argument_count > 2 || !(1..=65).contains(&syntax.precision)
                || scale > 30 || scale > syntax.precision {
                return Err(ColumnError::Unsupported);
            }
            let mut ty = builtin.type_ref();
            ty.typmod = ((syntax.precision as i32) << 16) + scale as i32 + 4;
            column.logical_type = Some(ty);
        }
        return Ok(column);
    }
    let integer = syntax.integer_declaration()
        .and_then(|input| input.map(IntegerDeclarationInput::bind).transpose())
        .map_err(|_| ColumnError::Unsupported)?;
    let temporal = match parser::temporal_declaration(&syntax).map_err(|_| ColumnError::Unsupported)? {
        Some(TemporalDeclaration::Timestamp(digits)) =>
            Some((ColumnKind::Timestamp, digits)),
        Some(TemporalDeclaration::DateTime(digits)) =>
            Some((ColumnKind::MysqlDateTime, digits)),
        _ => None,
    }.map(|(kind, digits)| {
        let precision = FractionalSecondsPrecision::new(digits).ok_or(ColumnError::Unsupported)?;
        Ok((kind, precision))
    }).transpose()?;
    let lob = allow_lobs.then(|| lob_kind(&syntax)).flatten();
    let (kind, size) = match (integer, temporal, lob) {
        (Some(_), _, _) if syntax.name == TypeName::Boolean => (ColumnKind::Boolean, 1),
        (Some(integer), _, _) => {
            let IntegerType::Signed(width) = integer.ty else { return Err(ColumnError::Unsupported); };
            let kind = ColumnKind::Signed(width);
            let size = sql_types::column::integer_display_precision(integer.ty) as u32;
            (kind, integer.declared_display_width.map_or(size, |width| width as u32))
        }
        (None, Some((ColumnKind::Timestamp, precision)), _) if case_sensitive => {
            // Seven represents unspecified precision, whose effective scale is six.
            (
                ColumnKind::PgTimestamp,
                if syntax.argument_count == 0 {
                    7
                } else {
                    precision.digits().into()
                },
            )
        }
        (None, Some((kind, precision)), _) => (
            kind,
            19 + u32::from(precision.digits()) + u32::from(precision.digits() > 0),
        ),
        (None, None, Some(lob)) => lob,
        (None, None, None)
            if syntax.argument_count == 0
                && !syntax.is_unsigned
                && !syntax.zerofill
                && matches!(syntax.name, TypeName::Float | TypeName::Double) =>
        {
            if syntax.name == TypeName::Float {
                (ColumnKind::Float32, 4)
            } else {
                (ColumnKind::Float64, 8)
            }
        }
        (None, None, None)
            if syntax.name == TypeName::VarChar
                && syntax.argument_count == 0
                && case_sensitive =>
        {
            (
                ColumnKind::CatalogScalar(sql_types::postgres::Builtin::Varchar),
                u16::MAX.into(),
            )
        }
        (None, None, None)
            if case_sensitive && (syntax.name == TypeName::Array
                || (syntax.name == TypeName::Named && syntax.argument_count == 0)) =>
        {
            (ColumnKind::Composite, u16::MAX.into())
        }
        (None, None, None) if syntax.name == TypeName::Date && syntax.argument_count == 0 => {
            (ColumnKind::Date, 10)
        }
        (None, None, None)
            if syntax.name == TypeName::Char
                && syntax.argument_count == 0
                && !syntax.binary
                && !syntax.has_charset
                && !syntax.has_collation =>
        {
            (ColumnKind::Utf8mb4Char, 1)
        }
        (None, None, None) => {
            if !syntax.has_length || syntax.argument_count != 1 || syntax.length == 0
                || syntax.length > u64::from(BinaryStringType::MAX_VARBINARY_BYTES)
            {
                return Err(ColumnError::Unsupported);
            }
            let kind = match syntax.name {
                TypeName::VarBinary => ColumnKind::Varbinary,
                TypeName::VarChar | TypeName::Char if !syntax.binary
                    && (!syntax.has_charset || syntax.charset.eq_ignore_ascii_case(b"utf8mb4"))
                    && (!syntax.has_collation || native_collation(syntax.collation)) => {
                    if syntax.name == TypeName::Char {
                        if syntax.length > u64::from(CharacterType::MAX_CHAR_WIDTH) {
                            return Err(ColumnError::Unsupported);
                        }
                        ColumnKind::Utf8mb4Char
                    } else {
                        ColumnKind::Utf8mb4
                    }
                }
                _ => return Err(ColumnError::Unsupported),
            };
            (kind, syntax.length as u32)
        }
    };
    let mut definition = ColumnDefinition::for_create(id, name.to_vec(), kind, size, 0, true);
    if let Some((_, precision)) = temporal {
        definition.storage.scale = i16::from(precision.digits());
        definition.storage.precision = 19 + i16::from(precision.digits());
    }
    Ok(definition)
}

fn bind_column_definitions<'a>(
    elements: impl IntoIterator<Item = &'a Node>,
    allow_lobs: bool,
    primary_keys: usize,
    case_sensitive: bool,
    mut constraints: Option<&mut InlineConstraints<'a>>,
    mut columns: Vec<ColumnDefinition>,
    mut sources: impl Iterator<Item = Vec<ColumnDefinition>>,
) -> Result<Vec<ColumnDefinition>, ColumnError> {
    let inherited = columns.len();
    let mut local = std::collections::BTreeSet::new();
    let mut explicit_nullable = vec![false; inherited];
    let mut table_primary = None;
    for item in elements {
        if item.like_clause().is_some() {
            for mut def in sources.next().ok_or(ColumnError::Unsupported)? {
                if columns.iter().any(|c| c.name == def.name) {
                    return Err(ColumnError::DuplicateColumn);
                }
                def.id = FIRST_USER_COLUMN_ID + columns.len() as i64;
                def.storage.id = def.id as u64;
                explicit_nullable.push(false);
                columns.push(def);
            }
            continue;
        }
        if let Some(key) = item.table_primary_key() {
            if let Some(output) = constraints.as_deref_mut() {
                output.primary = (!item.as_text().is_empty()).then(|| item.as_text());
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
            return Err(ColumnError::DuplicateColumn);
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
        let mut default = None;
        let mut autoincrement = false;
        for attribute in column.attributes {
            match attribute.kind() {
                // Resolve the storage preference after resolving the column type.
                NodeKind::PgStorage => {}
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
                    if !attribute.as_text().is_empty() || attribute.not_null_no_inherit() {
                        let output = constraints.as_deref_mut().ok_or(ColumnError::Unsupported)?;
                        if let Some(existing) = output.not_null.iter().find(|n| n.column == name) {
                            if existing.constraint.as_bytes() == attribute.as_text() {
                                continue;
                            }
                            return Err(ColumnError::ConflictingAttributes);
                        }
                        output.not_null.push(NotNullName {
                            validated: true,
                            no_inherit: attribute.not_null_no_inherit(),
                            column: name.to_vec(),
                            constraint: std::str::from_utf8(attribute.as_text())
                                .map_err(|_| ColumnError::Unsupported)?.to_owned(),
                        });
                    }
                }
                NodeKind::Nullable if nullable => allow_null = true,
                NodeKind::ColumnPrimaryKey if !key => {
                    key = true;
                    if let Some(output) = constraints.as_deref_mut() {
                        output.primary = (!attribute.as_text().is_empty()).then(|| attribute.as_text());
                    }
                }
                NodeKind::ColumnPrimaryKey => return Err(ColumnError::MultiplePrimaryKeys),
                NodeKind::NotNull | NodeKind::Nullable =>
                    return Err(ColumnError::ConflictingAttributes),
                NodeKind::UniqueKey => {
                    let output = constraints.as_deref_mut().ok_or(ColumnError::Unsupported)?;
                    let name = (!attribute.as_text().is_empty()).then(|| attribute.as_text());
                    output.unique.push((slot, name));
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
                NodeKind::Collation if matches!(kind, ColumnKind::Utf8mb4 | ColumnKind::Utf8mb4Char | ColumnKind::Text(_))
                    && native_collation(attribute.as_text()) => (),
                _ => return Err(ColumnError::Unsupported),
            }
        }
        if kind == ColumnKind::Timestamp && !allow_null {
            return Err(ColumnError::Unsupported);
        }
        let serial = constraints.as_deref().is_some_and(|c| c.serials.last() == Some(&slot));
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
            let parent = &columns[slot];
            if parent.data_type != definition.data_type || parent.size != definition.size {
                return Err(ColumnError::ConflictingAttributes);
            }
            definition.nullable &= parent.nullable;
            if !explicit_default && parent.storage.has_current_default {
                definition.storage.has_current_default = true;
                definition.storage.current_default_is_expression = parent.storage.current_default_is_expression;
                definition.storage.current_default.clone_from(&parent.storage.current_default);
            }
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
            if names.len() == 1 {
                columns[slot].key_position = 1;
            } else {
                let keys = &mut constraints.as_deref_mut().ok_or(ColumnError::Unsupported)?.composite_primary;
                if keys.contains(&columns[slot].name) {
                    return Err(ColumnError::DuplicateColumn);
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
            if !matches!(column.data_type, ColumnKind::Signed(_) | ColumnKind::Boolean) {
                if !case_sensitive || !column.data_type.supports_native_index_key() {
                    return Err(ColumnError::Unsupported);
                }
                // Keys that do not fit the integer locator use a separate
                // unique index, just like multi-column primary keys.
                column.key_position = 0;
                constraints.as_deref_mut().ok_or(ColumnError::Unsupported)?
                    .composite_primary.push(column.name.clone());
            }
            column.nullable = false;
        }
    }
    Ok(columns)
}

fn lob_kind(syntax: &parser::TypeSyntax<'_>) -> Option<(ColumnKind, u32)> {
    if syntax.argument_count != 0 || syntax.binary {
        return None;
    }
    let (tier, binary) = match syntax.name {
        TypeName::TinyText => (LobKind::Tiny, false),
        TypeName::Text => (LobKind::Regular, false),
        TypeName::MediumText => (LobKind::Medium, false),
        TypeName::LongText => (LobKind::Long, false),
        TypeName::TinyBlob => (LobKind::Tiny, true),
        TypeName::Blob => (LobKind::Regular, true),
        TypeName::MediumBlob => (LobKind::Medium, true),
        TypeName::LongBlob => (LobKind::Long, true),
        _ => return None,
    };
    if binary {
        (!syntax.has_charset && !syntax.has_collation).then_some((ColumnKind::Blob(tier), tier.max_bytes()))
    } else {
        ((!syntax.has_charset || syntax.charset.eq_ignore_ascii_case(b"utf8mb4"))
            && (!syntax.has_collation || native_collation(syntax.collation)))
            .then_some((ColumnKind::Text(tier), tier.max_bytes()))
    }
}

/// SERIAL expands to a regular nextval(regclass) expression. Use the same
/// pg_proc overload selection and assignment conversion as a written DEFAULT.
pub fn serial_default(
    catalog: &dyn crate::catalog::Builtins, sequence: catalog_types::Oid,
    target: sql_types::postgres::TypeRef,
) -> error::Result<query::Expr> {
    let reference = crate::overload::object_literal(sequence, sql_types::postgres::Builtin::Regclass.type_ref())?;
    let value = crate::overload::function(catalog, "nextval", vec![reference])?;
    crate::assignment_expression(catalog, value, target)
}

pub fn bind_identity(node: &Node, kind: ColumnKind) -> Result<catalog_types::column_history::Identity, ColumnError> {
    use catalog_types::column_history::Identity;
    let (always, options) = node.identity_definition().ok_or(ColumnError::Unsupported)?;
    Ok(Identity {
        always,
        sequence: catalog_types::Oid::INVALID,
        options: bind_sequence(options, kind)?,
    })
}

pub fn bind_sequence(
    options: impl Iterator<Item = (NodeKind, i64)>, kind: ColumnKind,
) -> Result<catalog_types::column_history::SequenceOptions, ColumnError> {
    use catalog_types::column_history::SequenceOptions;
    let (low, high) = SequenceOptions::bounds(kind).ok_or(ColumnError::IdentityType)?;
    let (mut start, mut step, mut min, mut max, mut cycle) = (None, None, None, None, None);
    let mut cache = None;
    for (option, value) in options {
        let dest = match option {
            NodeKind::SequenceStart => &mut start,
            NodeKind::SequenceIncrement => &mut step,
            NodeKind::SequenceMinimum => &mut min,
            NodeKind::SequenceMaximum => &mut max,
            NodeKind::SequenceCache => &mut cache,
            NodeKind::SequenceNoMinimum => {
                if min.replace(None).is_some() { return Err(ColumnError::ConflictingAttributes); }
                continue;
            }
            NodeKind::SequenceNoMaximum => {
                if max.replace(None).is_some() { return Err(ColumnError::ConflictingAttributes); }
                continue;
            }
            NodeKind::SequenceCycle => &mut cycle,
            _ => return Err(ColumnError::Unsupported),
        };
        if dest.replace(Some(value)).is_some() {
            return Err(ColumnError::ConflictingAttributes);
        }
    }
    match cache.flatten().unwrap_or(1) {
        1 => {}
        n if n < 1 => return Err(ColumnError::IdentityOptions),
        _ => return Err(ColumnError::Unsupported),
    }
    let (min, max, start, cycle) = (min.flatten(), max.flatten(), start.flatten(), cycle.flatten());
    let increment = step.flatten().unwrap_or(1);
    let min = min.unwrap_or(if increment > 0 { 1 } else { low });
    let max = max.unwrap_or(if increment > 0 { high } else { -1 });
    let start = start.unwrap_or(if increment > 0 { min } else { max });
    let spec = SequenceOptions {
        start, first: start,
        increment, min, max, cycle: cycle == Some(1),
    };
    spec.valid(kind).then_some(spec).ok_or(ColumnError::IdentityOptions)
}

pub fn column_default(kind: ColumnKind, size: u32, attribute: &Node) -> Result<Option<Vec<u8>>, ColumnError> {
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
                .ok().and_then(sql_types::postgres::parse_boolean)
                .ok_or(ColumnError::InvalidBoolean)?,
            _ => return Err(ColumnError::TypeMismatch),
        };
        return Ok(Some(vec![if value { b'1' } else { b'0' }]));
    }
    if let ColumnKind::Utf8mb4 | ColumnKind::Utf8mb4Char = kind {
        if syntax.form != DefaultForm::Literal || literal.kind != LiteralKind::String
            || !literal.charset.is_empty() || literal.concatenated
        {
            return Err(ColumnError::Unsupported);
        }
        let text = std::str::from_utf8(literal.text).map_err(|_| ColumnError::Unsupported)?;
        if text.chars().count() > size as usize {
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
        sql_types::IntegerWidth::Bits64
    };
    let IntegerDefault::Signed(value) = decode_integer(IntegerType::Signed(input_width), text.as_bytes())
        .map_err(ColumnError::IntegerDefault)? else {
            return Err(ColumnError::Unsupported);
        };
    Ok(Some(value.to_string().into_bytes()))
}

fn native_collation(name: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b"utf8mb4_general_ci")
}

#[cfg(test)]
mod tests {
    use super::*;
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    #[test]
    fn fixed_text_default_distinguishes_empty_string_from_no_default() {
        let sql = b"CREATE TABLE labels (id INT PRIMARY KEY, c CHAR(120) DEFAULT '' NOT NULL, d CHAR(60))";
        let parsed = parse(sql, SqlMode::default(), ParseMode::Sql,
            StackBounds { low: 0, high: usize::MAX }).unwrap();
        let columns = bind_columns(parsed.root().create_table().unwrap().elements).unwrap();
        assert!(columns[1].data_type == ColumnKind::Utf8mb4Char);
        assert_eq!(columns[1].size, 120);
        assert!(columns[1].storage.has_current_default);
        assert!(columns[1].storage.current_default.is_empty());
        assert!(!columns[2].storage.has_current_default);
    }

    #[test]
    fn create_binds_integer_defaults_as_catalog_bytes() {
        let sql = b"CREATE TABLE sbtest1 (id INTEGER NOT NULL, k INTEGER DEFAULT '0' NOT NULL, n TINYINT DEFAULT -128, PRIMARY KEY (id))";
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
    fn ordinary_create_binds_inline_and_table_primary_keys_in_declaration_order() {
        for sql in [
            b"CREATE TABLE ledger (memo VARCHAR(30) COLLATE utf8mb4_general_ci NULL, number INT PRIMARY KEY, raw VARBINARY(20), delta SMALLINT)".as_slice(),
            b"CREATE TABLE shipments (units SMALLINT, ref BIGINT, data VARBINARY(10), note VARCHAR(15), PRIMARY KEY(ref))".as_slice(),
        ] {
            let parsed = parse(sql, SqlMode::default(), ParseMode::Sql,
                StackBounds { low: 0, high: usize::MAX }).unwrap();
            let ddl = parsed.root().create_table().unwrap();
            validate_table_options(&ddl).unwrap_or_else(|_| {
                panic!("cannot admit table definition {}", String::from_utf8_lossy(sql))
            });
            let columns = bind_columns(ddl.elements)
                .unwrap_or_else(|_| panic!("cannot bind {}", String::from_utf8_lossy(sql)));
            assert_eq!(columns.len(), 4);
            assert!(columns[1].key_position == 1 && !columns[1].nullable);
        }
    }
}
