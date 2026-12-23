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

use ::sql_types::declaration::IntegerDeclarationInput;
use catalog_types::change::{NotNullName, FIRST_USER_COLUMN_ID};
use catalog_types::column_history::{ColumnDefinition, ColumnKind};
use catalog_types::integer_defaults::{decode_integer, IntegerDefault};
use charset::TextCollation;
use parser::{
    ColumnGeneration, ColumnPosition, DatabaseOption, IndexKind, IndexMethod, LiteralKind, Node, NodeKind,
    TypeName,
};

#[derive(Debug)]
pub enum ColumnError {
    IdentityType,
    IdentityOptions(catalog_types::column_history::SequenceError),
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

pub struct CreateIndex<'a> {
    pub timing: parser::ConstraintTiming,
    pub only: bool,
    pub concurrently: bool,
    pub method: IndexMethod,
    pub include: &'a [Node],
    pub predicate: Option<&'a Node>,
    pub keys: Vec<parser::IndexColumnSyntax<'a>>,
    pub schema: Option<&'a [u8]>,
    pub table: &'a [u8],
    pub name: Option<&'a [u8]>,
    pub column: Vec<u8>,
    pub unique: bool,
    pub nulls_not_distinct: bool,
    pub if_not_exists: bool,
}

pub fn create_index(node: &Node) -> Option<CreateIndex<'_>> {
    let index = node.create_index()?;
    let keys: Vec<_> = index.columns().collect();
    let key_name = keys.first()?.plain_name.unwrap_or_default();
    if !matches!(index.kind, IndexKind::Normal | IndexKind::Unique)
        || index.partition.is_some()
        || !index.hints.is_empty() || !index.options().is_empty() || index.name.as_ref().is_some_and(|name| name.schema.is_some())
        || keys.iter().any(|k| k.prefix.is_some()
            || (k.explicit_direction && index.method != parser::IndexMethod::Default))
    {
        return None;
    }
    Some(CreateIndex {
        timing: Default::default(),
        only: index.only,
        concurrently: index.concurrently,
        method: index.method,
        include: index.include,
        predicate: index.predicate,
        schema: index.table.schema.map(Node::as_text),
        table: index.table.table.as_text(),
        name: index.name.map(|n| n.table.as_text()),
        column: key_name.to_vec(),
        keys,
        nulls_not_distinct: index.nulls_not_distinct,
        unique: index.kind == IndexKind::Unique,
        if_not_exists: index.if_not_exists,
    })
}

pub struct CreateTable<'a> {
    pub syntax: parser::CreateTableSyntax<'a>,
    pub collation: Option<TextCollation>,
    pub ignored_engines: Vec<&'a [u8]>,
}

pub enum CreateTableError {
    Unsupported,
    InvalidEngine,
}

pub fn create_table(node: &Node) -> Result<CreateTable<'_>, CreateTableError> {
    let syntax = node.create_table().ok_or(CreateTableError::Unsupported)?;
    let ignored_engines = validate_table_options(&syntax)?;
    let collation = default_text_collation(syntax.options.iter().filter_map(Node::table_encoding_option))?;
    Ok(CreateTable { syntax, ignored_engines, collation })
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
        } else if option.table_encoding_option().is_none() {
            return Err(CreateTableError::Unsupported);
        }
    }
    Ok(ignored_engines)
}

/// An omitted declaration inherits the enclosing database or table default.
pub fn default_text_collation<'a>(options: impl IntoIterator<Item = DatabaseOption<'a>>)
    -> Result<Option<TextCollation>, CreateTableError>
{
    let mut charset = None;
    let mut collation = None;
    for option in options {
        match option {
            // Database bootstrap always creates a fresh UTF-8 catalog with C locale.
            DatabaseOption::Encoding(s) if s.eq_ignore_ascii_case("utf8") || s.eq_ignore_ascii_case("utf-8") => {}
            DatabaseOption::LcCollate("C" | "POSIX") | DatabaseOption::LcCtype("C" | "POSIX") => {}
            DatabaseOption::Template("template0") => {}
            DatabaseOption::Charset(name) => {
                charset = Some(charset::CharacterSet::from_sql_name(name.as_text())
                    .ok_or(CreateTableError::Unsupported)?);
            }
            DatabaseOption::Collation(name) => {
                collation = Some(TextCollation::from_sql_name(name.as_text())
                    .ok_or(CreateTableError::Unsupported)?);
            }
            _ => return Err(CreateTableError::Unsupported),
        }
    }
    if let Some(cs) = charset {
        if collation.is_some_and(|rule| rule.charset() != cs) {
            return Err(CreateTableError::Unsupported);
        }
        collation.get_or_insert(cs.default_collation());
    }
    Ok(collation)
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
    bind_columns_with_default(elements, allow_lobs, TextCollation::DEFAULT)
}

pub fn bind_columns_with_default<'a>(
    elements: impl IntoIterator<Item = &'a Node>,
    allow_lobs: bool,
    inherited: TextCollation,
) -> Result<Vec<ColumnDefinition>, ColumnError> {
    bind_column_definitions(elements, allow_lobs, inherited, 1, false, None, Vec::new(), std::iter::empty())

}

#[derive(Default)]
pub struct InlineConstraints<'a> {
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

pub fn bind_create_columns<'a>(
    elements: impl IntoIterator<Item = &'a Node>,
    allow_lobs: bool,
    constraints: &mut InlineConstraints<'a>,
) -> Result<Vec<ColumnDefinition>, ColumnError> {
    bind_column_definitions(
        elements,
        allow_lobs,
        TextCollation::DEFAULT,
        1,
        true,
        Some(constraints),
        Vec::new(),
        std::iter::empty(),
    )
}

pub fn bind_expanded_columns<'a>(
    elements: impl IntoIterator<Item = &'a Node>,
    constraints: &mut InlineConstraints<'a>,
    inherited: Vec<ColumnDefinition>,
    sources: impl Iterator<Item = Vec<ColumnDefinition>>,
) -> Result<Vec<ColumnDefinition>, ColumnError> {
    bind_column_definitions(
        elements,
        true,
        TextCollation::DEFAULT,
        1,
        true,
        Some(constraints),
        inherited,
        sources,
    )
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
    if case_sensitive && syntax.name == TypeName::Named && syntax.argument_count == 1
        && matches!(parser::expression::declared_type_name(data_type), Some((None | Some("pg_catalog"), "interval")))
    {
        let size = u32::try_from(syntax.length).map_err(|_| ColumnError::Unsupported)?;
        let ty = sql_types::Oid::INTERVAL.declared(size).ok_or(ColumnError::Unsupported)?;
        let (kind, size) = ColumnKind::from_type(&ty).ok_or(ColumnError::Unsupported)?;
        let mut column = ColumnDefinition::for_create(id, name.to_vec(), kind, size, 0, true);
        column.sql_type = Some(ty);
        return Ok(column);
    }
    if case_sensitive && syntax.name == TypeName::Time && syntax.argument_count <= 1 {
        use sql_types::Oid;
        let oid = match parser::expression::declared_type_name(data_type) {
            Some((_, "timetz")) => Oid::TIME_WITH_TIME_ZONE,
            _ => Oid::TIME,
        };
        let ty = if syntax.has_scale {
            oid.declared(syntax.scale.min(6) as u32).ok_or(ColumnError::Unsupported)?
        } else {
            oid.sql_type()
        };
        let (kind, size) = ColumnKind::from_type(&ty).ok_or(ColumnError::Unsupported)?;
        let mut column = ColumnDefinition::for_create(id, name.to_vec(), kind, size, 0, true);
        column.sql_type = Some(ty);
        return Ok(column);
    }
    if case_sensitive && syntax.name == TypeName::Bit {
        use sql_types::Oid;
        let oid = if syntax.spelling == "varbit" { Oid::VARBIT } else { Oid::BIT };
        let ty = if syntax.has_length {
            oid.declared(syntax.length.try_into().map_err(|_| ColumnError::Unsupported)?)
        } else if oid == Oid::BIT {
            oid.declared(1)
        } else {
            Some(oid.sql_type())
        }.ok_or(ColumnError::Unsupported)?;
        let (kind, size) = ColumnKind::from_type(&ty).ok_or(ColumnError::Unsupported)?;
        let mut column = ColumnDefinition::for_create(id, name.to_vec(), kind, size, 0, true);
        column.sql_type = Some(ty);
        return Ok(column);
    }
    if case_sensitive && syntax.name == TypeName::Decimal && !syntax.is_unsigned && !syntax.zerofill {
        let builtin = sql_types::postgres::Oid::NUMERIC;
        let (kind, size) = ColumnKind::from_type(&builtin.sql_type()).ok_or(ColumnError::Unsupported)?;
        let mut column = ColumnDefinition::for_create(id, name.to_vec(), kind, size, 0, true);
        if syntax.has_precision {
            let scale = if syntax.has_scale { syntax.scale } else { 0 };
            let precision = u16::try_from(syntax.precision).map_err(|_| ColumnError::Unsupported)?;
            let scale = i16::try_from(scale as i64).map_err(|_| ColumnError::Unsupported)?;
            column.sql_type = Some(sql_types::SqlType::numeric(precision,scale).ok_or(ColumnError::Unsupported)?);
        }
        return Ok(column);
    }
    let integer = syntax.integer_declaration()
        .and_then(|input| input.map(IntegerDeclarationInput::bind).transpose())
        .map_err(|_| ColumnError::Unsupported)?;
    let temporal = if case_sensitive && syntax.name == TypeName::Timestamp && syntax.argument_count <= 1 {
        let precision = if syntax.argument_count == 0 { 6 } else { syntax.scale };
        Some((
            ColumnKind::PgTimestamp,
            sql_types::FractionalSecondsPrecision::new(precision).ok_or(ColumnError::Unsupported)?,
        ))
    } else {
        None
    };
    let text = TextCollation::resolve(
        syntax.has_charset.then_some(syntax.charset),
        syntax.has_collation.then_some(syntax.collation),
        TextCollation::DEFAULT,
    )
    .ok_or(ColumnError::Unsupported)?;
    let lob = allow_lobs
        .then(|| lob_kind(&syntax, text, !syntax.has_charset && !syntax.binary && !syntax.has_collation))
        .flatten();
    let (kind, size) = match (integer, temporal, lob) {
        (Some(_), _, _) if syntax.name == TypeName::Boolean => (ColumnKind::Boolean, 1),
        (Some(integer), _, _) => {
            syntax.integer_sql_type().ok_or(ColumnError::Unsupported)?;
            let width=integer.integer_type;
            let kind = ColumnKind::Signed(width);
            let size = catalog_types::integer_display_precision(width) as u32;
            (kind, integer.declared_display_width.map_or(size, |width| width as u32))
        }
        (None, Some((ColumnKind::PgTimestamp, precision)), _) if case_sensitive => {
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
                (ColumnKind::Float4, 4)
            } else {
                (ColumnKind::Float8, 8)
            }
        }
        (None, None, None)
            if syntax.name == TypeName::VarChar
                && syntax.argument_count == 0
                && case_sensitive =>
        {
            (
                ColumnKind::CatalogScalar(sql_types::postgres::Oid::VARCHAR),
                u16::MAX.into(),
            )
        }
        (None, None, None)
            if case_sensitive && (syntax.name == TypeName::Array
                || (syntax.name == TypeName::Named && syntax.argument_count == 0)) =>
        {
            (ColumnKind::Composite, u16::MAX.into())
        }
        (None, None, None) if case_sensitive && syntax.name == TypeName::Date && syntax.argument_count == 0 => {
            (ColumnKind::Date, 10)
        }
        (None, None, None)
            if syntax.name == TypeName::Char
                && syntax.argument_count == 0
                && !syntax.binary
                && !syntax.has_charset
                && !syntax.has_collation =>
        {
            // The catalog name bpchar omits the length constraint. Only
            // SQL CHAR and CHARACTER default to one character.
            if case_sensitive && matches!(parser::expression::explicit_type_name(data_type), Some((_, "bpchar"))) {
                ColumnKind::catalog_scalar(sql_types::Oid::BPCHAR).ok_or(ColumnError::Unsupported)?
            } else {
                (ColumnKind::Char(text), 1)
            }
        }
        (None, None, None) => {
            let limit = if case_sensitive && matches!(syntax.name, TypeName::Char | TypeName::VarChar) {
                sql_types::SqlType::MAX_CHARACTERS as u64
            } else if syntax.name == TypeName::Char {
                u64::from(sql_types::SqlType::MAX_CHAR_WIDTH)
            } else {
                u64::from(sql_types::SqlType::MAX_VARBINARY_BYTES)
            };
            if !syntax.has_length || syntax.argument_count != 1 || syntax.length == 0
                || syntax.length > limit
            {
                return Err(ColumnError::Unsupported);
            }
            let kind = match syntax.name {
                TypeName::VarBinary => ColumnKind::Varbinary,
                TypeName::VarChar | TypeName::Char if !syntax.binary
                    && (!syntax.has_charset || syntax.charset.eq_ignore_ascii_case(b"utf8mb4"))
                    && (!syntax.has_collation || TextCollation::resolve(None,Some(syntax.collation),text).is_some()) => {
                    if syntax.name == TypeName::Char {
                        ColumnKind::Char(text)
                    } else {
                        ColumnKind::Varchar(text)
                    }
                }
                _ => return Err(ColumnError::Unsupported),
            };
            (kind, syntax.length as u32)
        }
    };
    let mut definition = ColumnDefinition::for_create(id, name.to_vec(), kind, size, 0, true);
    // Native LOB declarations share their catalog type OIDs with text
    // and bytea, but do not opt into PostgreSQL tuple compression.
    if lob.is_some() && (!case_sensitive || syntax.name != TypeName::Text) {
        definition.storage_strategy = Some(catalog_types::column_history::StorageStrategy::Plain);
    }
    if let Some((_, precision)) = temporal {
        definition.storage.scale = i16::from(precision.digits());
        definition.storage.precision = 19 + i16::from(precision.digits());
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
    elements: impl IntoIterator<Item = &'a Node>,
    allow_lobs: bool,
    inherited: TextCollation,
    primary_keys: usize,
    case_sensitive: bool,
    mut constraints: Option<&mut InlineConstraints<'a>>,
    mut columns: Vec<ColumnDefinition>,
    mut sources: impl Iterator<Item = Vec<ColumnDefinition>>,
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

fn lob_kind(syntax: &parser::TypeSyntax<'_>, text: TextCollation, raw_bytes: bool) -> Option<(ColumnKind, u32)> {
    if syntax.argument_count != 0 {
        return None;
    }
    let (tier, binary) = match syntax.name {
        TypeName::TinyText => (::sql_types::LobSize::Tiny, false),
        TypeName::Text => (::sql_types::LobSize::Normal, false),
        TypeName::MediumText => (::sql_types::LobSize::Medium, false),
        TypeName::LongText => (::sql_types::LobSize::Long, false),
        TypeName::TinyBlob => (::sql_types::LobSize::Tiny, true),
        TypeName::Blob => (::sql_types::LobSize::Normal, true),
        TypeName::MediumBlob => (::sql_types::LobSize::Medium, true),
        TypeName::LongBlob => (::sql_types::LobSize::Long, true),
        _ => return None,
    };
    if binary {
        raw_bytes.then_some((ColumnKind::Blob(tier), tier.max_bytes()))
    } else {
        Some((ColumnKind::Text(tier, text), tier.max_bytes()))
    }
}

/// SERIAL expands to a regular nextval(regclass) expression. Use the same
/// pg_proc overload selection and assignment conversion as a written DEFAULT.
pub fn serial_default(
    catalog: &dyn crate::catalog::Builtins,
    sequence: catalog_types::Oid,
    target: sql_types::SqlType,
) -> error::Result<query::Expr> {
    let reference = crate::overload::object_literal(sequence, sql_types::postgres::Oid::REGCLASS.sql_type())?;
    let value = crate::overload::function(catalog, "nextval", vec![reference])?;
    crate::assignment_expression(catalog, value, target)
}

pub fn bind_identity(node: &Node, kind: ColumnKind) -> Result<catalog_types::column_history::Identity, ColumnError> {
    use catalog_types::column_history::Identity;
    if catalog_types::column_history::SequenceOptions::bounds(kind).is_none() {
        return Err(ColumnError::IdentityType);
    }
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
    sequence_changes(options)?.apply(kind, None).map_err(ColumnError::IdentityOptions)
}

pub fn sequence_changes(
    options: impl Iterator<Item = (NodeKind, i64)>,
) -> Result<catalog_types::column_history::SequenceChanges, ColumnError> {
    let mut changes = catalog_types::column_history::SequenceChanges::default();
    for (option, n) in options {
        let repeated = match option {
            NodeKind::SequenceStart => changes.start.replace(n).is_some(),
            NodeKind::SequenceIncrement => changes.increment.replace(n).is_some(),
            NodeKind::SequenceMinimum => changes.min.replace(Some(n)).is_some(),
            NodeKind::SequenceMaximum => changes.max.replace(Some(n)).is_some(),
            NodeKind::SequenceNoMinimum => changes.min.replace(None).is_some(),
            NodeKind::SequenceNoMaximum => changes.max.replace(None).is_some(),
            NodeKind::SequenceCycle => changes.cycle.replace(n != 0).is_some(),
            NodeKind::SequenceCache => changes.cache.replace(n).is_some(),
            NodeKind::SequenceRestart => changes.restart.replace(None).is_some(),
            NodeKind::SequenceRestartWith => changes.restart.replace(Some(n)).is_some(),
            _ => return Err(ColumnError::Unsupported),
        };
        if repeated { return Err(ColumnError::ConflictingAttributes); }
    }
    Ok(changes)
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
        let sql = b"CREATE TABLE words (id INT PRIMARY KEY, a VARCHAR(4), b CHAR(4) COLLATE C, c TEXT CHARACTER SET utf8) DEFAULT COLLATE C";
        let parsed = parse(sql, SqlMode::default(), ParseMode::Sql, StackBounds { low: 0, high: usize::MAX }).unwrap();
        let table = create_table(parsed.root()).unwrap_or_else(|_| panic!("text table"));
        let columns = bind_columns_with_default(table.syntax.elements, true, table.collation.unwrap()).unwrap();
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
            "SMALLINT UNSIGNED",
            "BIGINT UNSIGNED",
            "INT ZEROFILL",
            "TIMESTAMP",
            "TIMESTAMP(3)",
            "DATETIME(6)",
            "DATE",
            "TIME",
            "YEAR",
            "JSON",
            "BINARY(8)",
            "BIT(7)",
            "ENUM('yes','no')",
            "SET('yes','no')",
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
            b"CREATE TABLE ledger (memo VARCHAR(30) COLLATE C NULL, number INT PRIMARY KEY, raw VARBINARY(20), delta SMALLINT)".as_slice(),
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
