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

use sql_parser::{
    BinaryNotation, ExternalFormatKind, FileOptionKind, FileOutputDefinition, IntoKind,
    LiteralKind, LoadFormatKind, Node, NodeKind, ParameterEffects, decode_binary_literal,
    external_format_option, file_option, load_format_option,
};

use crate::{BindError, QueryContext, types::{ColumnType, ScalarType}};

pub(crate) fn into_placement_error<E>(nested: bool, view_definition: bool) -> Option<BindError<E>> {
    if nested {
        Some(BindError::InappropriateInto)
    } else if view_definition {
        Some(BindError::ViewInto)
    } else {
        None
    }
}

pub enum OutputTarget<'sql> {
    Variables(Vec<Vec<u8>>),
    File(Box<FileOutput<'sql>>),
    InvalidVariable(IntoVariableError<'sql>),
}

#[derive(Clone, Copy)]
pub enum IntoVariableError<'sql> {
    Undeclared(&'sql [u8]),
    UnsupportedPrepared,
}

impl<'sql> IntoVariableError<'sql> {
    pub(crate) fn new(name: &'sql [u8], prepared: bool) -> Self {
        if prepared { Self::UnsupportedPrepared } else { Self::Undeclared(name) }
    }

    pub(crate) fn bind_error<E>(self) -> BindError<E> {
        match self {
            Self::Undeclared(name) => BindError::UndeclaredIntoVariable(name.to_vec()),
            Self::UnsupportedPrepared => BindError::UnsupportedPreparedIntoVariable,
        }
    }
}

impl OutputTarget<'_> {
    pub(crate) fn variable_error<E>(&self) -> Option<BindError<E>> {
        match self {
            Self::InvalidVariable(error) => Some(error.bind_error()),
            _ => None,
        }
    }
}

pub(crate) fn variable_projection_type(ty: ColumnType, collation: u16) -> ColumnType {
    if !matches!(
        ty.scalar,
        ScalarType::DateTime | ScalarType::Timestamp | ScalarType::Date | ScalarType::Time
            | ScalarType::Year | ScalarType::MysqlDate | ScalarType::MysqlDateTime
    ) {
        return ty;
    }
    // Match the implicit temporal cast applied while materializing INTO.
    ColumnType {
        scalar: ScalarType::Varchar,
        precision: -1,
        scale: -1,
        length: 64,
        length_in_characters: true,
        collation,
        ..ty
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) enum IntoVariables {
    #[default]
    Procedural,
    Text,
    Prepared,
}

pub struct FileOutput<'sql> {
    pub dumpfile: bool,
    pub charset: Option<Vec<u8>>,
    pub fields: Vec<FileField>,
    pub optionally_enclosed: bool,
    pub invalid_delimiter: bool,
    pub options: Vec<FileSetting<'sql>>,
    pub csv: Vec<CsvSetting<'sql>>,
}

pub enum FileSetting<'sql> {
    Single(bool),
    MaxSize(FileSize<'sql>),
    BufferSize(FileSize<'sql>),
}

pub enum FileSize<'sql> {
    Bytes(i64),
    Capacity(&'sql [u8]),
    InvalidInteger,
    Negative,
}

pub enum CsvSetting<'sql> {
    Encoding(&'sql [u8]),
    Defaults,
    FieldTerminator(CsvExpression<'sql>),
    LineTerminator(CsvExpression<'sql>),
    Escape(CsvExpression<'sql>),
    Enclosure { value: CsvExpression<'sql>, optional: bool },
    NullIf { values: &'sql [Node], origin: &'sql Node },
    SkipHeader(u64),
    ParseHeader(bool),
    SkipBlankLines(bool),
    TrimSpace(bool),
    EmptyFieldAsNull(bool),
    IgnoreLastEmptyColumn(bool),
    Compression(&'sql [u8]),
    Hex,
    Base64,
    FileExtension(&'sql [u8]),
    Error(CsvError<'sql>),
}

pub struct CsvExpression<'sql> {
    pub expression: &'sql Node,
    pub origin: &'sql Node,
}

pub enum CsvError<'sql> {
    UnknownFormat(&'sql [u8]),
    MissingFormatType,
    InvalidSkipHeader,
    SkipParseHeaderConflict,
    UnknownBinaryFormat(&'sql [u8]),
    FileExtensionSeparator,
}

pub struct FileField {
    pub kind: FileFieldKind,
    pub parameter: Option<usize>,
    pub bytes: Vec<u8>,
    pub binary: bool,
}

#[derive(Clone, Copy)]
pub enum FileFieldKind {
    Name,
    FieldTerminated,
    Enclosed,
    Escaped,
    LineTerminated,
}

pub(crate) fn bind_target<'sql>(
    syntax: &'sql Node,
    context: QueryContext<'_>,
) -> Option<Option<OutputTarget<'sql>>> {
    let Some(query) = syntax.as_query() else {
        return Some(None);
    };
    if let Some(variables) = query.into_variables() {
        let mut names = Vec::with_capacity(variables.len());
        for variable in variables {
            if variable.kind() == NodeKind::UserVariable {
                names.push((context.fold_identifier)(variable.as_text()));
            } else if variable.kind() == NodeKind::Ident {
                return match context.into_variables {
                    IntoVariables::Procedural => None,
                    mode => Some(Some(OutputTarget::InvalidVariable(IntoVariableError::new(
                        variable.as_text(), matches!(mode, IntoVariables::Prepared),
                    )))),
                };
            } else {
                return None;
            }
        }
        return Some(Some(OutputTarget::Variables(names)));
    }
    let Some((kind, file)) = query.into_file() else {
        return Some(None);
    };
    let output = bind_file(kind, file, context.parameterization)?;
    Some(Some(OutputTarget::File(Box::new(output))))
}

pub fn bind_file<'sql>(
    kind: IntoKind,
    file: FileOutputDefinition<'sql>,
    effects: Option<&ParameterEffects>,
) -> Option<FileOutput<'sql>> {
    let mut output = FileOutput {
        dumpfile: kind == IntoKind::Dumpfile,
        charset: file.charset.map(<[u8]>::to_vec),
        fields: vec![bind_field(FileFieldKind::Name, file.filename, effects)?],
        optionally_enclosed: false,
        invalid_delimiter: false,
        options: file.file_options.iter().map(bind_file_setting).collect::<Option<_>>()?,
        csv: bind_csv(file.external_format)?,
    };
    for option in file.fields.iter().chain(file.lines).map(load_format_option) {
        let field_kind = match option.kind {
            LoadFormatKind::FieldTerminated => {
                // A later FIELDS TERMINATED BY clears an earlier delimiter error.
                output.invalid_delimiter = false;
                FileFieldKind::FieldTerminated
            }
            LoadFormatKind::Enclosed | LoadFormatKind::OptionallyEnclosed => FileFieldKind::Enclosed,
            LoadFormatKind::Escaped => FileFieldKind::Escaped,
            LoadFormatKind::LineTerminated => FileFieldKind::LineTerminated,
            LoadFormatKind::LineStarting => continue,
            _ => return None,
        };
        output.optionally_enclosed |= option.kind == LoadFormatKind::OptionallyEnclosed;
        let field = bind_field(field_kind, option.value, effects)?;
        if matches!(field_kind, FileFieldKind::Enclosed | FileFieldKind::Escaped) {
            if field.parameter.is_some() {
                return None;
            }
            if field.bytes.len() > 1 {
                output.invalid_delimiter = true;
                continue;
            }
        }
        output.fields.push(field);
    }
    Some(output)
}

pub(crate) fn file_literal_bytes(literal: &sql_parser::ExpressionLiteral<'_>) -> Vec<u8> {
    if literal.binary_notation == BinaryNotation::None {
        literal.text.to_vec()
    } else {
        decode_binary_literal(literal.text, literal.binary_notation)
    }
}

fn bind_field(kind: FileFieldKind, syntax: &Node, effects: Option<&ParameterEffects>) -> Option<FileField> {
    let parameter = effects.and_then(|effects| effects.binding(syntax))
        .map(|binding| binding.parameter_index);
    let literal = syntax.literal()?;
    if !matches!(literal.kind, LiteralKind::String | LiteralKind::Binary) {
        return None;
    }
    let binary = literal.binary_notation != BinaryNotation::None;
    let bytes = if parameter.is_some() {
        Vec::new()
    } else {
        file_literal_bytes(&literal)
    };
    Some(FileField { kind, parameter, bytes, binary })
}

fn bind_file_setting(node: &Node) -> Option<FileSetting<'_>> {
    let option = file_option(node);
    let literal = option.value.literal()?;
    let size = || match literal.kind {
        LiteralKind::String => FileSize::Capacity(literal.text),
        LiteralKind::Integer | LiteralKind::Unsigned => match i64::try_from(literal.integer) {
            Ok(bytes) => FileSize::Bytes(bytes),
            Err(_) => FileSize::Negative,
        },
        _ => FileSize::InvalidInteger,
    };
    Some(match option.kind {
        FileOptionKind::Single => FileSetting::Single(literal.integer != 0),
        FileOptionKind::MaxFileSize => FileSetting::MaxSize(size()),
        FileOptionKind::BufferSize => FileSetting::BufferSize(size()),
    })
}

fn bind_csv(options: &[Node]) -> Option<Vec<CsvSetting<'_>>> {
    use CsvError::*;
    use ExternalFormatKind as Kind;
    if options.is_empty() {
        return Some(Vec::new());
    }
    let mut settings = Vec::with_capacity(options.len() + 1);
    let mut has_type = false;
    for option in options.iter().map(external_format_option) {
        match option.kind {
            Kind::Encoding => settings.push(CsvSetting::Encoding(trim(option.value.as_text(), |byte| byte == b' '))),
            Kind::Type => {
                let name = trim(option.value.as_text(), |byte| byte == b' ');
                if name.eq_ignore_ascii_case(b"csv") {
                    has_type = true;
                } else if !has_type {
                    settings.push(CsvSetting::Error(UnknownFormat(name)));
                    return Some(settings);
                }
            }
            _ => (),
        }
    }
    if !has_type {
        settings.push(CsvSetting::Error(MissingFormatType));
        return Some(settings);
    }
    settings.push(CsvSetting::Defaults);
    let mut skip_header = 0;
    let mut parse_header = false;
    for node in options {
        let option = external_format_option(node);
        let expression = || CsvExpression { expression: option.value, origin: node };
        let flag = || Some(option.value.literal()?.integer != 0);
        let value = match option.kind {
            Kind::Type | Kind::Encoding => continue,
            Kind::FieldTerminated => CsvSetting::FieldTerminator(expression()),
            Kind::LineTerminated => CsvSetting::LineTerminator(expression()),
            Kind::Escaped => CsvSetting::Escape(expression()),
            Kind::Enclosed | Kind::OptionallyEnclosed => CsvSetting::Enclosure {
                value: expression(), optional: option.kind == Kind::OptionallyEnclosed,
            },
            Kind::NullIf => CsvSetting::NullIf { values: option.values, origin: node },
            Kind::SkipHeader => {
                let literal = option.value.literal()?;
                skip_header = literal.integer;
                if !matches!(literal.kind, LiteralKind::Integer | LiteralKind::Unsigned) {
                    CsvSetting::Error(InvalidSkipHeader)
                } else if parse_header && skip_header as i64 > 0 {
                    CsvSetting::Error(SkipParseHeaderConflict)
                } else {
                    CsvSetting::SkipHeader(skip_header)
                }
            }
            Kind::ParseHeader => {
                if skip_header as i64 > 0 {
                    CsvSetting::Error(SkipParseHeaderConflict)
                } else {
                    parse_header = flag()?;
                    if parse_header && skip_header == 0 {
                        skip_header = 1;
                        settings.push(CsvSetting::SkipHeader(skip_header));
                    }
                    CsvSetting::ParseHeader(parse_header)
                }
            }
            Kind::SkipBlankLines => CsvSetting::SkipBlankLines(flag()?),
            Kind::TrimSpace => CsvSetting::TrimSpace(flag()?),
            Kind::EmptyFieldAsNull => CsvSetting::EmptyFieldAsNull(flag()?),
            Kind::IgnoreLastEmptyColumn => CsvSetting::IgnoreLastEmptyColumn(flag()?),
            Kind::Compression => CsvSetting::Compression(option.value.as_text()),
            Kind::BinaryFormat => {
                let name = trim(option.value.as_text(), |byte| matches!(byte, b' ' | b'\t'..=b'\r'));
                if name.eq_ignore_ascii_case(b"hex") {
                    CsvSetting::Hex
                } else if name.eq_ignore_ascii_case(b"base64") {
                    CsvSetting::Base64
                } else {
                    CsvSetting::Error(UnknownBinaryFormat(name))
                }
            }
            Kind::FileExtension => {
                let extension = trim(option.value.as_text(), |byte| byte == b' ');
                if extension.contains(&b'/') {
                    CsvSetting::Error(FileExtensionSeparator)
                } else {
                    CsvSetting::FileExtension(extension)
                }
            }
        };
        let failed = matches!(value, CsvSetting::Error(_));
        settings.push(value);
        if failed { break; }
    }
    Some(settings)
}

fn trim(mut bytes: &[u8], remove: fn(u8) -> bool) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if !remove(first) { break; }
        bytes = rest;
    }
    while let Some((&last, rest)) = bytes.split_last() {
        if !remove(last) { break; }
        bytes = rest;
    }
    bytes
}
