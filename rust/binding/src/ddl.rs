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
use catalog_metadata::change::FIRST_USER_COLUMN_ID;
use catalog_metadata::column_history::{ColumnDefinition, ColumnKind};
use catalog_metadata::integer_defaults::{decode_integer, IntegerDefault};

#[derive(Debug)]
pub enum ColumnError { Unsupported, UnknownColumn }

pub struct CreateIndex<'a> {
    pub database: Option<&'a [u8]>,
    pub table: &'a [u8],
    pub name: &'a [u8],
    pub keys: Vec<parser::IndexColumnSyntax<'a>>,
    pub unique: bool,
    pub if_not_exists: bool,
}

pub fn create_index(node: &Node) -> Option<CreateIndex<'_>> {
    let index = node.create_index()?;
    use parser::BinaryOperator::{Add, Divide, Multiply, Subtract};
    let keys: Vec<_> = index.columns().collect();
    if keys.is_empty() || keys.len() > 32 || keys.iter().any(|key| {
        key.prefix.is_some() || key.explicit_direction || (key.plain_name.is_none()
            && !key.expression.as_binary().is_some_and(|op| matches!(op.operator(), Add | Subtract | Multiply | Divide)))
    }) {
        return None;
    }
    if !matches!(index.kind, IndexKind::Normal | IndexKind::Unique)
        || index.method != IndexMethod::Default || index.partition.is_some()
        || !index.hints.is_empty() || !index.options().is_empty() || index.name.database.is_some()
    {
        return None;
    }
    Some(CreateIndex {
        database: index.table.database.map(Node::as_text),
        table: index.table.table.as_text(),
        name: index.name.table.as_text(),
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
    if !ddl.hints.is_empty() {
        return Err(CreateTableError::Unsupported);
    }
    let mut ignored_engines = Vec::new();
    for option in ddl.options {
        if matches!(option.kind(), NodeKind::StorageParameters | NodeKind::LegacyOids) {
            continue;
        }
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
    bind_columns_with_lobs(elements, false, false)
}

pub fn bind_index_expression(
    expression: &Node, columns: &[catalog_metadata::Column], context: crate::BindingContext<'_>,
    catalog: &impl crate::BindingCatalog,
) -> Option<crate::BoundExpr> {
    let table = catalog_metadata::Table {
        id: 0, version: 0, has_triggers: false, columns: columns.to_vec(),
    };
    crate::constraint::bind_stored_expression(expression, Some(table), 0,
        crate::constraint::StoredExpression::Index, context, catalog)
}

pub fn bind_check(
    expression: &Node,
    columns: &[catalog_metadata::Column],
    context: crate::BindingContext<'_>,
    catalog: &impl crate::BindingCatalog,
) -> Option<crate::BoundExpr> {
    let table = catalog_metadata::Table {
        id: 0, version: 0, has_triggers: false, columns: columns.to_vec(),
    };
    crate::constraint::bind_stored_expression(expression, Some(table), 0,
        crate::constraint::StoredExpression::Check, context, catalog)
}

pub fn bind_columns_with_lobs<'a>(
    elements: impl IntoIterator<Item = &'a Node>, allow_lobs: bool, native_storage: bool,
) -> Result<Vec<ColumnDefinition>, ColumnError> {
    bind_column_definitions(elements, allow_lobs, 1, native_storage)
}

pub fn bind_added_column(definition: &Node) -> Result<ColumnDefinition, ColumnError> {
    let mut columns = bind_column_definitions([definition], true, 0, true)?;
    columns.pop().ok_or(ColumnError::Unsupported)
}

fn bind_column_definitions<'a>(
    elements: impl IntoIterator<Item = &'a Node>,
    allow_lobs: bool,
    primary_keys: usize,
    native_storage: bool,
) -> Result<Vec<ColumnDefinition>, ColumnError> {
    let mut columns: Vec<ColumnDefinition> = Vec::new();
    let mut explicit_nullable = Vec::new();
    let mut table_primary = None;
    for item in elements {
        if let Some(key) = item.table_primary_key() {
            let [name] = key.names else { return Err(ColumnError::Unsupported); };
            if key.hash || key.comment.is_some() || table_primary.replace(name.as_text()).is_some() {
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
            Some(TemporalDeclaration::Timestamp(digits)) if native_storage => {
                // A timestamp without time zone represents wall time.
                let precision = if syntax.has_scale { digits } else { 6 };
                Some((ColumnKind::MysqlDateTime, precision))
            }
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
        let extended = native_storage.then(|| domain_kind(column.data_type, &syntax)).flatten()
            .map(|kind| (ColumnKind::Domain(kind), i32::MAX as u32));
        let (kind, size) = match (integer, temporal, lob.or(extended)) {
            (Some(_), _, _) if native_storage && syntax.name == TypeName::Boolean =>
                (ColumnKind::Domain(sql_types::DomainType::Boolean), 1),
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
            (None, None, None) if native_storage && syntax.name == TypeName::Date && syntax.argument_count == 0 =>
                (ColumnKind::Date, 10),
            (None, None, Some(lob)) => lob,
            (None, None, None) if syntax.argument_count == 0 && !syntax.is_unsigned
                && !syntax.zerofill && matches!(syntax.name, TypeName::Float | TypeName::Double) => {
                if syntax.name == TypeName::Float {
                    (ColumnKind::Floating(sql_types::FloatingWidth::Single), 4)
                } else {
                    (ColumnKind::Floating(sql_types::FloatingWidth::Double), 8)
                }
            }
            (None, None, None) if syntax.name == TypeName::Char && syntax.argument_count == 0
                && !syntax.binary && !syntax.has_charset && !syntax.has_collation =>
                (ColumnKind::Utf8mb4Char, 1),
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
        let mut key = false;
        let mut nullable = true;
        let mut allow_null = false;
        let mut default = None;
        let mut autoincrement = false;
        for attribute in column.attributes {
            match attribute.kind() {
                NodeKind::CheckConstraint if native_storage && attribute.check_constraint().is_some() => (),
                NodeKind::NotNull if !allow_null => nullable = false,
                NodeKind::Nullable if nullable => allow_null = true,
                NodeKind::ColumnPrimaryKey if !key => key = true,
                NodeKind::AutoIncrement if !autoincrement => autoincrement = true,
                NodeKind::ColumnDefault if default.is_none() => {
                    default = Some(column_default(kind, size, attribute)?);
                }
                NodeKind::Collation if matches!(kind, ColumnKind::Utf8mb4 | ColumnKind::Utf8mb4Char | ColumnKind::Text(_))
                    && (native_collation(attribute.as_text()) || native_storage &&
                        matches!(attribute.as_text(), b"C" | b"POSIX" | b"default")) => (),
                _ => return Err(ColumnError::Unsupported),
            }
        }
        if kind == ColumnKind::Timestamp && !allow_null {
            return Err(ColumnError::Unsupported);
        }
        explicit_nullable.push(allow_null);
        let mut definition = ColumnDefinition::for_create(
            FIRST_USER_COLUMN_ID + columns.len() as i64,
            name.to_vec(), kind, size, i64::from(key), nullable,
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
    if let Some(name) = table_primary {
        if columns.iter().any(|column| column.key_position != 0) {
            return Err(ColumnError::Unsupported);
        }
        columns.iter_mut().find(|column| catalog_metadata::name_matches(false, &column.name, name))
            .ok_or(ColumnError::UnknownColumn)?.key_position = 1;
    }
    if columns.iter().filter(|column| column.key_position != 0).count() > primary_keys {
        return Err(ColumnError::Unsupported);
    }
    for (column, explicit_null) in columns.iter_mut().zip(explicit_nullable) {
        if column.storage.autoincrement && (column.key_position != 1 || column.storage.has_current_default) {
            return Err(ColumnError::Unsupported);
        }
        if column.key_position != 0 {
            if explicit_null || !matches!(column.data_type, ColumnKind::Signed(_)) {
                return Err(ColumnError::Unsupported);
            }
            column.nullable = false;
        }
    }
    Ok(columns)
}

fn domain_kind(node: &Node, ty: &parser::TypeSyntax<'_>) -> Option<sql_types::DomainType> {
    use sql_types::{DomainType as D, FloatingWidth, IntegerWidth};
    if ty.argument_count != 0 || ty.is_unsigned || ty.zerofill {
        return None;
    }
    Some(match ty.name {
        TypeName::Row => D::Record,
        TypeName::Name => D::Name,
        TypeName::Tid => D::Tid,
        TypeName::Xid => D::Xid,
        TypeName::OidVector => D::OidVector,
        TypeName::Lseg => D::Lseg,
        TypeName::Path => D::Path,
        TypeName::Box => D::Box,
        TypeName::Money => D::Money,
        TypeName::Interval => D::Interval,
        TypeName::Geometry => match ty.geometry {
            parser::GeometryType::Point => D::Point,
            parser::GeometryType::Polygon => D::Polygon,
            _ => return None,
        },
        TypeName::Array => {
            let parser::CollectionChildren::Array(element) = node.collection_children()? else { return None };
            let item = element.declared_type()?;
            if item.argument_count != 0 || item.is_unsigned || item.zerofill {
                return None;
            }
            match item.name {
                TypeName::SmallInteger => D::IntegerArray(IntegerWidth::Bits16),
                TypeName::Integer => D::IntegerArray(IntegerWidth::Bits32),
                TypeName::BigInteger => D::IntegerArray(IntegerWidth::Bits64),
                TypeName::Float => D::FloatArray(FloatingWidth::Single),
                TypeName::Double => D::FloatArray(FloatingWidth::Double),
                _ => return None,
            }
        }
        _ => return None,
    })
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

fn column_default(kind: ColumnKind, size: u32, attribute: &Node) -> Result<Vec<u8>, ColumnError> {
    use parser::DefaultForm;

    let syntax = parser::default_expression(attribute);
    let literal = syntax.node.literal().ok_or(ColumnError::Unsupported)?;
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
        return Ok(literal.text.to_vec());
    }
    if kind == ColumnKind::Domain(sql_types::DomainType::Boolean) && literal.kind == LiteralKind::Boolean {
        return Ok(if literal.integer == 0 { b"f" } else { b"t" }.to_vec());
    }
    let text = match (syntax.form, literal.kind) {
        (DefaultForm::Literal | DefaultForm::Positive | DefaultForm::NegateDecimal | DefaultForm::NegateValue,
            LiteralKind::Decimal | LiteralKind::Float) if matches!(kind, ColumnKind::Floating(_)) => {
            let digits = std::str::from_utf8(literal.text).map_err(|_| ColumnError::Unsupported)?;
            if matches!(syntax.form, DefaultForm::NegateDecimal | DefaultForm::NegateValue) {
                format!("-{digits}")
            } else {
                digits.to_owned()
            }
        }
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
    if let ColumnKind::Floating(width) = kind {
        let value = text.parse::<f64>().map_err(|_| ColumnError::Unsupported)?;
        if !value.is_finite() || (width == sql_types::FloatingWidth::Single && !(value as f32).is_finite()) {
            return Err(ColumnError::Unsupported);
        }
        return Ok(text.into_bytes());
    }
    let ColumnKind::Signed(width) = kind else { return Err(ColumnError::Unsupported) };
    let IntegerDefault::Signed(value) = decode_integer(IntegerType::Signed(width), text.as_bytes())
        .map_err(|_| ColumnError::Unsupported)? else {
            return Err(ColumnError::Unsupported);
        };
    Ok(value.to_string().into_bytes())
}

fn native_collation(name: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b"utf8mb4_general_ci")
}

#[cfg(test)]
mod tests {
    use super::*;
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    #[test]
    fn postgres_create_table_forms_parse() {
        for sql in [
            "CREATE TABLE as_select1 AS SELECT * FROM pg_class WHERE relkind = 'r'",
            "CREATE TABLE as_select1 AS SELECT 1 as a",
        ] {
            let parsed = parse(sql.as_bytes(), SqlMode::default(), ParseMode::Sql,
                StackBounds { low: 0, high: usize::MAX }).unwrap();
            assert!(parsed.root().create_table().unwrap().query.is_some());
        }
    }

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
