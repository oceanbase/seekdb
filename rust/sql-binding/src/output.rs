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
    BinaryNotation, IntoKind, LiteralKind, LoadFormatKind, Node, NodeKind, decode_binary_literal,
    load_format_option,
};

use crate::QueryContext;

pub enum OutputTarget {
    Variables(Vec<Vec<u8>>),
    File(Box<FileOutput>),
}

pub struct FileOutput {
    pub dumpfile: bool,
    pub charset: Option<Vec<u8>>,
    pub fields: Vec<FileField>,
    pub optionally_enclosed: bool,
    pub invalid_delimiter: bool,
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

pub(crate) fn bind_target(
    syntax: &Node,
    context: QueryContext<'_>,
) -> Option<Option<OutputTarget>> {
    let Some(query) = syntax.as_query() else {
        return Some(None);
    };
    if let Some(variables) = query.into_variables() {
        let names = variables.iter().map(|variable| {
            let name = variable.as_text();
            (variable.kind() == NodeKind::UserVariable && name.is_ascii())
                .then(|| name.to_ascii_lowercase())
        }).collect::<Option<_>>()?;
        return Some(Some(OutputTarget::Variables(names)));
    }
    let Some((kind, file)) = query.into_file() else {
        return Some(None);
    };
    if query.set_query().is_some() || !file.external_format.is_empty() || !file.file_options.is_empty() {
        return None;
    }
    let mut output = FileOutput {
        dumpfile: kind == IntoKind::Dumpfile,
        charset: file.has_charset.then(|| file.charset.to_vec()),
        fields: vec![bind_field(FileFieldKind::Name, file.filename, context)?],
        optionally_enclosed: false,
        invalid_delimiter: false,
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
        let field = bind_field(field_kind, option.value, context)?;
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
    Some(Some(OutputTarget::File(Box::new(output))))
}

fn bind_field(kind: FileFieldKind, syntax: &Node, context: QueryContext<'_>) -> Option<FileField> {
    let parameter = context.parameterization.and_then(|effects| effects.binding(syntax))
        .map(|binding| binding.parameter_index);
    let literal = syntax.literal()?;
    if !matches!(literal.kind, LiteralKind::String | LiteralKind::Binary) {
        return None;
    }
    let binary = literal.binary_notation != BinaryNotation::None;
    let bytes = if parameter.is_some() {
        Vec::new()
    } else if binary {
        decode_binary_literal(literal.text, literal.binary_notation)
    } else {
        literal.text.to_vec()
    };
    Some(FileField { kind, parameter, bytes, binary })
}
