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

use parser::{
    ColumnGeneration, ColumnPosition, DatabaseOption, IndexKind, IndexMethod, LiteralKind, Node,
    NodeKind, TypeName,
};
use ::sql_types::{declaration::IntegerDeclarationInput, Oid};
use charset::TextCollation;
use catalog_types::change::{NotNullName, FIRST_USER_COLUMN_ID};
use catalog_types::column_history::{ColumnDefinition, ColumnKind};
use catalog_types::integer_defaults::{decode_integer, IntegerDefault};

#[derive(Debug)]
pub enum ColumnError {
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
    pub schema: Option<&'a [u8]>,
    pub table: &'a [u8],
    pub name: Vec<u8>,
    pub column: Vec<u8>,
    pub unique: bool,
    pub if_not_exists: bool,
}

pub fn create_index(node: &Node) -> Option<CreateIndex<'_>> {
    let index = node.create_index()?;
    let mut keys = index.columns();
    let key = keys.next()?;
    let key_name = key.plain_name?;
    if !matches!(index.kind, IndexKind::Normal | IndexKind::Unique)
        || index.method != IndexMethod::Default || index.partition.is_some()
        || !index.hints.is_empty() || !index.options().is_empty() || index.name.schema.is_some()
        || keys.len() != 0 || key.prefix.is_some() || key.explicit_direction
    {
        return None;
    }
    Some(CreateIndex {
        schema: index.table.schema.map(Node::as_text),
        table: index.table.table.as_text(),
        name: index.name.table.as_text().to_vec(),
        column: key_name.to_vec(),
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
    if ddl.temporary || ddl.partition.is_some() || ddl.query.is_some() || !ddl.hints.is_empty() {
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
    elements: impl IntoIterator<Item = &'a Node>, allow_lobs: bool, inherited: TextCollation,
) -> Result<Vec<ColumnDefinition>, ColumnError> {
    bind_column_definitions(elements, allow_lobs, inherited, 1, false, None)

}

#[derive(Default)]
pub struct InlineConstraints<'a> {
    pub not_null: Vec<NotNullName>,
    pub primary: Option<&'a [u8]>,
    pub unique: Vec<(usize, Option<&'a [u8]>)>,
}

pub fn bind_create_columns<'a>(
    elements: impl IntoIterator<Item = &'a Node>, allow_lobs: bool, constraints: &mut InlineConstraints<'a>,
) -> Result<Vec<ColumnDefinition>, ColumnError> {
    bind_column_definitions(elements, allow_lobs, TextCollation::DEFAULT, 1, true, Some(constraints))
}

pub fn bind_added_column(definition: &Node) -> Result<(ColumnDefinition, Vec<NotNullName>), ColumnError> {
    let mut constraints = InlineConstraints::default();
    let mut columns = bind_column_definitions([definition], true, TextCollation::DEFAULT, 0, true, Some(&mut constraints))?;
    if !constraints.unique.is_empty() {
        return Err(ColumnError::Unsupported);
    }
    Ok((columns.pop().ok_or(ColumnError::Unsupported)?, constraints.not_null))
}

fn bind_column_definitions<'a>(
    elements: impl IntoIterator<Item = &'a Node>,
    allow_lobs: bool,
    inherited: TextCollation,
    primary_keys: usize,
    case_sensitive: bool,
    mut constraints: Option<&mut InlineConstraints<'a>>,
) -> Result<Vec<ColumnDefinition>, ColumnError> {
    let mut columns: Vec<ColumnDefinition> = Vec::new();
    let mut explicit_nullable = Vec::new();
    let mut table_primary = None;
    for item in elements {
        if let Some(key) = item.table_primary_key() {
            if let Some(output) = constraints.as_deref_mut() {
                output.primary = (!item.as_text().is_empty()).then(|| item.as_text());
            }
            let [name] = key.names else { return Err(ColumnError::Unsupported); };
            if table_primary.replace(name.as_text()).is_some() {
                return Err(ColumnError::MultiplePrimaryKeys);
            }
            if key.hash || key.comment.is_some() {
                return Err(ColumnError::Unsupported);
            }
            continue;
        }
        let column = item.as_column_definition().ok_or(ColumnError::Unsupported)?;
        if column.generation != ColumnGeneration::None || column.position != ColumnPosition::None {
            return Err(ColumnError::Unsupported);
        }
        let [name] = parser::name_parts(column.name) else { return Err(ColumnError::Unsupported); };
        let name = name.as_text();
        if columns.iter().any(|column| catalog_types::name_matches(case_sensitive, &column.name, name)) {
            return Err(ColumnError::DuplicateColumn);
        }
        let syntax = parser::expression::type_syntax(column.data_type);
        let integer = syntax
            .integer_declaration()
            .and_then(|input| input.map(IntegerDeclarationInput::bind).transpose())
            .map_err(|_| ColumnError::Unsupported)?;
        // Validate every clause, including a type modifier followed by a
        // separate column attribute. A later C must not mask an old name.
        let mut declared = syntax.has_collation;
        let mut text = TextCollation::resolve(
            syntax.has_charset.then_some(syntax.charset),
            syntax.has_collation.then_some(syntax.collation),
            inherited,
        ).ok_or(ColumnError::Unsupported)?;
        for attr in column.attributes.iter().filter(|attr| attr.kind() == NodeKind::Collation) {
            text = TextCollation::resolve(
                syntax.has_charset.then_some(syntax.charset), Some(attr.as_text()), inherited,
            ).ok_or(ColumnError::Unsupported)?;
            declared = true;
        }
        if integer.is_some() && (syntax.has_charset || declared) {
            return Err(ColumnError::Unsupported);
        }
        // BINARY on a text declaration requests byte ordering, already provided by C.
        let binary = !syntax.has_charset && !syntax.binary && !declared;
        let lob = allow_lobs.then(|| lob_kind(&syntax, text, binary)).flatten();
        let (kind, size) = match (integer, lob) {
            (Some(integer), _) => {
                let ty = syntax
                    .integer_sql_type()
                    .ok_or(ColumnError::Unsupported)?;
                let kind = if ty == Oid::BOOL.sql_type() {
                    ColumnKind::Boolean
                } else {
                    ColumnKind::Signed(integer.integer_type)
                };
                let size = integer.declared_display_width.unwrap_or_else(||
                    catalog_types::integer_display_precision(integer.integer_type)
                );
                (kind, size as u32)
            }
            (None, Some(lob)) => lob,
            (None, None) => {
                if !syntax.has_length
                    || syntax.argument_count != 1
                    || syntax.length == 0
                    || syntax.length > u64::from(::sql_types::SqlType::MAX_VARBINARY_BYTES)
                {
                    return Err(ColumnError::Unsupported);
                }
                let kind = match syntax.name {
                    TypeName::VarBinary if binary => ColumnKind::Varbinary,
                    TypeName::VarChar | TypeName::Char => {
                        if syntax.name == TypeName::Char {
                            if syntax.length > u64::from(::sql_types::SqlType::MAX_CHAR_WIDTH) {
                                return Err(ColumnError::Unsupported);
                            }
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
        let mut key = false;
        let mut nullable = true;
        let mut allow_null = false;
        let mut default = None;
        let mut autoincrement = false;
        for attribute in column.attributes {
            match attribute.kind() {
                NodeKind::NotNull if !allow_null => {
                    nullable = false;
                    if !attribute.as_text().is_empty() {
                        let output = constraints.as_deref_mut().ok_or(ColumnError::Unsupported)?;
                        if let Some(existing) = output.not_null.iter().find(|n| n.column == name) {
                            if existing.constraint.as_bytes() == attribute.as_text() {
                                continue;
                            }
                            return Err(ColumnError::ConflictingAttributes);
                        }
                        output.not_null.push(NotNullName {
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
                    output.unique.push((columns.len(), name));
                }
                NodeKind::AutoIncrement if !autoincrement => autoincrement = true,
                NodeKind::ColumnDefault if default.is_none() => {
                    default = Some(column_default(kind, size, attribute)?);
                }
                NodeKind::ColumnDefault => return Err(ColumnError::ConflictingAttributes),
                NodeKind::Collation if matches!(kind, ColumnKind::Varchar(_) | ColumnKind::Char(_) | ColumnKind::Text(..)) => (),
                _ => return Err(ColumnError::Unsupported),
            }
        }
        explicit_nullable.push(allow_null);
        let mut definition = ColumnDefinition::for_create(
            FIRST_USER_COLUMN_ID + columns.len() as i64,
            name.to_vec(), kind, size, i64::from(key), nullable,
        );
        if declared {
            // The database default and explicit C select the same UTF-8
            // comparison implementation, but pg_attribute distinguishes them.
            let oid = Oid::for_text_collation(text);
            let ty = definition.sql_type.as_ref().ok_or(ColumnError::Unsupported)?;
            definition.sql_type = Some(ty.with_collation_oid(oid).ok_or(ColumnError::Unsupported)?);
        }
        definition.storage.autoincrement = autoincrement;
        if let Some(bytes) = default.flatten() {
            definition.storage.has_current_default = true;
            definition.storage.has_original_default = true;
            definition.storage.current_default = bytes.clone();
            definition.storage.original_default = bytes;
        }
        columns.push(definition);
    }
    if let Some(name) = table_primary {
        if columns.iter().any(|column| column.key_position != 0) {
            return Err(ColumnError::MultiplePrimaryKeys);
        }
        columns.iter_mut().find(|column| catalog_types::name_matches(case_sensitive, &column.name, name))
            .ok_or(ColumnError::UnknownColumn)?.key_position = 1;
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
                return Err(ColumnError::Unsupported);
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
        let charset = rule.charset();
        let bytes = charset::CharacterSet::Utf8mb4
            .convert_to(charset, literal.text)
            .map_err(|_| ColumnError::Unsupported)?;
        let count = charset.char_count(&bytes).map_err(|_| ColumnError::Unsupported)?;
        if count > size as usize {
            return Err(ColumnError::Unsupported);
        }
        return Ok(Some(bytes.into_owned()));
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
