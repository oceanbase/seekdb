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
use sql_types::{declaration::IntegerDeclarationInput, BinaryStringType, CharacterType, FractionalSecondsPrecision, IntegerType, IntegerWidth, LobKind, TemporalDeclaration};
use catalog_metadata::change::FIRST_USER_COLUMN_ID;
use catalog_metadata::column_history::{ColumnDefinition, ColumnKind};
use catalog_metadata::integer_defaults::{decode_integer, IntegerDefault};

#[derive(Debug)]
pub enum ColumnError { Unsupported, UnknownColumn }

pub struct CreateIndex<'a> {
    pub database: Option<&'a [u8]>,
    pub table: &'a [u8],
    pub name: &'a [u8],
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
        || !index.hints.is_empty() || !index.options().is_empty() || index.name.database.is_some()
        || keys.len() != 0 || key.prefix.is_some() || key.explicit_direction
    {
        return None;
    }
    Some(CreateIndex {
        database: index.table.database.map(Node::as_text),
        table: index.table.table.as_text(),
        name: index.name.table.as_text(),
        column: key_name.to_vec(),
        unique: index.kind == IndexKind::Unique,
        if_not_exists: index.if_not_exists,
    })
}

use sql_types::{CharacterSet, TextCollation};

pub struct CreateTable<'a> {
    pub syntax: parser::CreateTableSyntax<'a>,
    pub ignored_engines: Vec<&'a [u8]>,
    pub default_collation: TextCollation,
}

pub enum CreateTableError {
    Unsupported,
    InvalidEngine,
}

pub fn create_table(node: &Node) -> Result<CreateTable<'_>, CreateTableError> {
    let syntax = node.create_table().ok_or(CreateTableError::Unsupported)?;
    let (ignored_engines, default_collation) = validate_table_options(&syntax)?;
    Ok(CreateTable { syntax, ignored_engines, default_collation })
}

fn validate_table_options<'a>(
    ddl: &parser::CreateTableSyntax<'a>,
) -> Result<(Vec<&'a [u8]>, TextCollation), CreateTableError> {
    if ddl.temporary || ddl.query.is_some() || !ddl.hints.is_empty() {
        return Err(CreateTableError::Unsupported);
    }
    let mut ignored_engines = Vec::new();
    let mut collation = TextCollation::Utf8mb4GeneralCi;
    for option in ddl.options {
        if let Some(engine) = option.table_option_engine() {
            let name = engine.as_text();
            if !name.eq_ignore_ascii_case(b"InnoDB") && !name.eq_ignore_ascii_case(b"MyISAM") {
                return Err(CreateTableError::InvalidEngine);
            }
            ignored_engines.push(name);
        } else {
            match option.table_encoding_option() {
                Some(DatabaseOption::Charset(name))
                    if CharacterSet::from_sql_name(name.as_text()) == Some(CharacterSet::Utf8mb4) => {}
                Some(DatabaseOption::Collation(name)) => {
                    collation = TextCollation::from_sql_name(name.as_text())
                        .ok_or(CreateTableError::Unsupported)?;
                }
                _ => return Err(CreateTableError::Unsupported),
            }
        }
    }
    Ok((ignored_engines, collation))
}

pub fn bind_columns(elements: &[Node]) -> Result<Vec<ColumnDefinition>, ColumnError> {
    bind_column_elements(elements)
}

pub fn bind_column_elements<'a>(elements: impl IntoIterator<Item = &'a Node>) -> Result<Vec<ColumnDefinition>, ColumnError> {
    bind_table_columns(elements, false, false, false, TextCollation::Utf8mb4GeneralCi)
}

pub fn bind_table_columns<'a>(
    elements: impl IntoIterator<Item = &'a Node>,
    allow_lobs: bool,
    allow_hidden_key: bool,
    force_document_id: bool,
    default_collation: TextCollation,
) -> Result<Vec<ColumnDefinition>, ColumnError> {
    let mut columns: Vec<ColumnDefinition> = Vec::new();
    let mut explicit_nullable = Vec::new();
    let mut table_primary = None;
    for item in elements {
        if let Some(key) = item.table_primary_key() {
            if key.names.is_empty() || key.names.len() > 64 || (!allow_hidden_key && key.names.len() != 1)
                || key.hash || key.comment.is_some() || table_primary.replace(key.names).is_some()
            {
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
        if columns.iter().any(|column| catalog_metadata::name_matches(false, &column.name, name)) {
            return Err(ColumnError::Unsupported);
        }
        let syntax = parser::expression::type_syntax(column.data_type);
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
            (Some(integer), _, _) => {
                let IntegerType::Signed(width) = integer.ty else { return Err(ColumnError::Unsupported); };
                let kind = ColumnKind::Signed(width);
                let size = sql_types::column::integer_display_precision(integer.ty) as u32;
                (kind, integer.declared_display_width.map_or(size, |width| width as u32))
            }
            (None, Some((kind, precision)), _) => (
                kind,
                19 + u32::from(precision.digits()) + u32::from(precision.digits() > 0),
            ),
            (None, None, Some(lob)) => lob,
            (None, None, None) => {
                if !syntax.has_length || syntax.argument_count != 1 || syntax.length == 0
                    || syntax.length > u64::from(BinaryStringType::MAX_VARBINARY_BYTES)
                {
                    return Err(ColumnError::Unsupported);
                }
                let kind = match syntax.name {
                    TypeName::VarBinary => ColumnKind::Varbinary,
                    TypeName::VarChar | TypeName::Char
                        if !syntax.has_charset || CharacterSet::from_sql_name(syntax.charset) == Some(CharacterSet::Utf8mb4) => {
                        if syntax.name == TypeName::Char {
                            if syntax.length > u64::from(CharacterType::MAX_CHAR_WIDTH) {
                                return Err(ColumnError::Unsupported);
                            }
                            ColumnKind::Char
                        } else {
                            ColumnKind::Varchar
                        }
                    }
                    _ => return Err(ColumnError::Unsupported),
                };
                (kind, syntax.length as u32)
            }
        };
        let mut text_collation = if kind.supports_native_fulltext() {
            Some(if syntax.has_collation {
                TextCollation::from_sql_name(syntax.collation).ok_or(ColumnError::Unsupported)?
            } else if syntax.has_charset {
                CharacterSet::from_sql_name(syntax.charset)
                    .and_then(CharacterSet::default_collation)
                    .ok_or(ColumnError::Unsupported)?
            } else {
                default_collation
            })
        } else {
            if syntax.has_collation {
                return Err(ColumnError::Unsupported);
            }
            None
        };
        let mut key = false;
        let mut unique = false;
        let mut nullable = true;
        let mut allow_null = false;
        let mut default = None;
        let mut autoincrement = false;
        for attribute in column.attributes {
            match attribute.kind() {
                NodeKind::NotNull if !allow_null => nullable = false,
                NodeKind::Nullable if nullable => allow_null = true,
                NodeKind::ColumnPrimaryKey if !key => key = true,
                NodeKind::UniqueKey if allow_hidden_key && !unique => unique = true,
                NodeKind::AutoIncrement if !autoincrement => autoincrement = true,
                NodeKind::ColumnDefault if default.is_none() => {
                    default = Some(column_default(kind, size, attribute)?);
                }
                NodeKind::Collation if text_collation.is_some() => {
                    text_collation = Some(TextCollation::from_sql_name(attribute.as_text())
                        .ok_or(ColumnError::Unsupported)?);
                }
                _ => return Err(ColumnError::Unsupported),
            }
        }
        if let Some(collation) = text_collation.filter(|_| syntax.binary) {
            text_collation = Some(collation.character_set().binary_collation()
                .ok_or(ColumnError::Unsupported)?);
        }
        if kind == ColumnKind::Timestamp && !allow_null {
            return Err(ColumnError::Unsupported);
        }
        explicit_nullable.push(allow_null);
        let mut definition = ColumnDefinition::for_create(
            FIRST_USER_COLUMN_ID + columns.len() as i64,
            name.to_vec(), kind, text_collation, size, i64::from(key), nullable,
        );
        definition.storage.autoincrement = autoincrement;
        if let Some((_, precision)) = temporal {
            definition.storage.scale = i16::from(precision.digits());
            definition.storage.precision = 19 + i16::from(precision.digits());
        }
        if let Some(bytes) = default {
            definition.storage.has_current_default = true;
            definition.storage.has_original_default = true;
            definition.storage.current_default = bytes.clone();
            definition.storage.original_default = bytes;
        }
        columns.push(definition);
    }
    if let Some(names) = table_primary {
        if columns.iter().any(|column| column.key_position != 0) {
            return Err(ColumnError::Unsupported);
        }
        for (position, name) in names.iter().enumerate() {
            let column = columns.iter_mut().find(|column| {
                catalog_metadata::name_matches(false, &column.name, name.as_text())
            }).ok_or(ColumnError::UnknownColumn)?;
            if column.key_position != 0 {
                return Err(ColumnError::Unsupported);
            }
            column.key_position = position as i64 + 1;
        }
    }
    let key_count = columns.iter().filter(|column| column.key_position != 0).count();
    let add_heap_key = key_count == 0 && allow_hidden_key && !columns.is_empty();
    if (key_count == 0 && !add_heap_key) || (key_count > 1 && table_primary.is_none()) {
        return Err(ColumnError::Unsupported);
    }
    let mut add_document_id = key_count > 1 || (force_document_id && !add_heap_key);
    for (column, explicit_null) in columns.iter_mut().zip(explicit_nullable) {
        if column.storage.autoincrement && (column.key_position != 1 || column.storage.has_current_default) {
            return Err(ColumnError::Unsupported);
        }
        if column.key_position == 0 {
            continue;
        }
        if explicit_null {
            return Err(ColumnError::Unsupported);
        }
        match column.data_type {
            ColumnKind::Signed(_) => {}
            ColumnKind::Char | ColumnKind::Varchar | ColumnKind::Varbinary if allow_hidden_key => {
                add_document_id = true;
            }
            _ => return Err(ColumnError::Unsupported),
        }
        column.nullable = false;
    }
    if add_heap_key || add_document_id {
        const IDENTIFIER_COLUMN_ID: i64 = 1;
        let name: &[u8] = if add_heap_key { b"__pk_increment" } else { b"__fts_doc_id" };
        if columns.iter().any(|column| catalog_metadata::name_matches(false, &column.name, name)) {
            return Err(ColumnError::Unsupported);
        }
        let mut identifier = ColumnDefinition::for_create(
            IDENTIFIER_COLUMN_ID, name.to_vec(), ColumnKind::Varbinary, None, 16, i64::from(add_heap_key), false,
        );
        identifier.visible = false;
        if add_heap_key {
            columns.insert(0, identifier);
        } else {
            columns.push(identifier);
        }
    }
    Ok(columns)
}

fn lob_kind(syntax: &parser::TypeSyntax<'_>) -> Option<(ColumnKind, u32)> {
    if syntax.argument_count != 0 {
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
        (!syntax.binary && !syntax.has_charset && !syntax.has_collation)
            .then_some((ColumnKind::Blob(tier), tier.max_bytes()))
    } else {
        (!syntax.has_charset || CharacterSet::from_sql_name(syntax.charset) == Some(CharacterSet::Utf8mb4))
            .then_some((ColumnKind::Text(tier), tier.max_bytes()))
    }
}

fn column_default(kind: ColumnKind, size: u32, attribute: &Node) -> Result<Vec<u8>, ColumnError> {
    use parser::DefaultForm;

    let syntax = parser::default_expression(attribute);
    let literal = syntax.node.literal().ok_or(ColumnError::Unsupported)?;
    if let ColumnKind::Varchar | ColumnKind::Char = kind {
        if syntax.form != DefaultForm::Literal || literal.kind != LiteralKind::String
            || !literal.charset.is_empty() || literal.concatenated
        {
            return Err(ColumnError::Unsupported);
        }
        let text = std::str::from_utf8(literal.text).map_err(|_| ColumnError::Unsupported)?;
        if text.chars().count() > size as usize {
            return Err(ColumnError::Unsupported);
        }
        return Ok(literal.text.to_vec());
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
    let IntegerDefault::Signed(value) = decode_integer(IntegerType::Signed(width), text.as_bytes())
        .map_err(|_| ColumnError::Unsupported)? else {
            return Err(ColumnError::Unsupported);
        };
    Ok(value.to_string().into_bytes())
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
        assert!(columns[1].data_type == ColumnKind::Char);
        assert_eq!(columns[1].text_collation, Some(TextCollation::Utf8mb4GeneralCi));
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
