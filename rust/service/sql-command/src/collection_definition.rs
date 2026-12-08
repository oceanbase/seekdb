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

use std::fmt::Write;

use crate::column_definition::{character_type, ColumnTypeError};
use type_rules::declared_integer_type;
use parser::{
    type_parameter_integer_part, CollectionChildren, Node, TypeName,
};
use sql_types::{IntegerType, IntegerWidth};

pub(crate) const MAX_VARCHAR_ELEMENT_LENGTH: i32 = 262_144;
const MAX_VECTOR_DIMENSION: u64 = 16_000;
const MAX_COLLECTION_DEPTH: u8 = 6;

#[derive(Clone, Copy, Debug)]
pub enum CollectionError {
    UnsupportedElement,
    CollectionKey,
    BinaryElement,
    Depth,
    VectorDimension,
    VarcharLength,
    InvalidSyntax,
}

pub(crate) fn bind(node: &Node) -> Result<String, ColumnTypeError<'_>> {
    let mut descriptor = String::new();
    write_collection(node, &mut descriptor, 1)?;
    Ok(descriptor)
}

fn write_collection<'a>(
    node: &'a Node,
    descriptor: &mut String,
    depth: u8,
) -> Result<(), ColumnTypeError<'a>> {
    if depth > MAX_COLLECTION_DEPTH {
        return Err(CollectionError::Depth.into());
    }
    let children = node.collection_children().ok_or(CollectionError::InvalidSyntax)?;
    match children {
        CollectionChildren::Array(element) => {
            descriptor.push_str("ARRAY(");
            write_nested(element, descriptor, depth)?;
            descriptor.push(')');
        }
        CollectionChildren::Map { key, value } => {
            if key.collection_children().is_some() {
                return Err(CollectionError::CollectionKey.into());
            }
            descriptor.push_str("MAP(");
            write_scalar(key, descriptor)?;
            descriptor.push(',');
            write_nested(value, descriptor, depth)?;
            descriptor.push(')');
        }
        CollectionChildren::Vector => {
            let syntax = node.declared_type().ok_or(CollectionError::InvalidSyntax)?;
            let dimension = match syntax.parameters.first() {
                Some(parameter) => type_parameter_integer_part(parameter)?.unwrap_or(syntax.length),
                None => syntax.length,
            };
            if !(1..=MAX_VECTOR_DIMENSION).contains(&dimension) {
                return Err(CollectionError::VectorDimension.into());
            }
            write!(descriptor, "VECTOR({dimension})").expect("writing to String");
        }
        CollectionChildren::SparseVector => descriptor.push_str("SPARSEVECTOR"),
    }
    Ok(())
}

fn write_nested<'a>(
    node: &'a Node,
    descriptor: &mut String,
    depth: u8,
) -> Result<(), ColumnTypeError<'a>> {
    match node.collection_children() {
        Some(CollectionChildren::Map { .. } | CollectionChildren::SparseVector) => {
            Err(CollectionError::UnsupportedElement.into())
        }
        Some(_) => write_collection(node, descriptor, depth + 1),
        None => write_scalar(node, descriptor),
    }
}

fn write_scalar<'a>(node: &'a Node, descriptor: &mut String) -> Result<(), ColumnTypeError<'a>> {
    let syntax = node.declared_type().ok_or(CollectionError::InvalidSyntax)?;
    if matches!(syntax.name, TypeName::VarChar | TypeName::VarBinary) {
        if syntax.name == TypeName::VarBinary {
            return Err(CollectionError::BinaryElement.into());
        }
        let width = character_type(&syntax, false)?
            .and_then(|ty| ty.length).ok_or(CollectionError::InvalidSyntax)?;
        if width > MAX_VARCHAR_ELEMENT_LENGTH {
            return Err(CollectionError::VarcharLength.into());
        }
        write!(descriptor, "VARCHAR({width})").expect("writing to String");
        return Ok(());
    }
    // Character length syntax permits saturation even if the leaf type is unsupported.
    if !matches!(syntax.name, TypeName::Char | TypeName::Binary | TypeName::Text | TypeName::Blob) {
        for parameter in syntax.parameters {
            type_parameter_integer_part(parameter)?;
        }
    }
    let name = match declared_integer_type(&syntax) {
        Some(ty) => {
            use IntegerWidth::*;
            let (width, unsigned) = match ty {
                IntegerType::Signed(width) => (width, false),
                IntegerType::Unsigned(width) => (width, true),
            };
            let name = match width {
                Bits8 => "TINYINT",
                Bits16 => "SMALLINT",
                Bits24 => return Err(CollectionError::UnsupportedElement.into()),
                Bits32 => "INT",
                Bits64 => "BIGINT",
            };
            descriptor.push_str(name);
            if unsigned {
                descriptor.push_str(" UNSIGNED");
            }
            return Ok(());
        }
        None if syntax.name == TypeName::Float => "FLOAT",
        None if syntax.name == TypeName::Double => "DOUBLE",
        None => return Err(CollectionError::UnsupportedElement.into()),
    };
    descriptor.push_str(name);
    if syntax.is_unsigned || syntax.zerofill {
        descriptor.push_str(" UNSIGNED");
    }
    Ok(())
}
