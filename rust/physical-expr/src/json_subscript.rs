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

//! Translate typed SQL subscripts into path steps. Only the first step
//! chooses the root container when the original SQL value is NULL.
use crate::{postgres, Error, ScalarValue};
use sql_error::{Diagnostic, SqlState};

fn text(value: &ScalarValue) -> Result<Option<&str>, Error> {
    value
        .as_bytes()?
        .map(|bytes| std::str::from_utf8(bytes).map_err(|_| Error::InvalidText))
        .transpose()
}

fn key(value: &ScalarValue) -> Result<String, Error> {
    if let Ok(Some(index)) = value.as_i64() {
        return Ok(index.to_string());
    }
    text(value)?.map(str::to_owned).ok_or_else(|| {
        Error::Function(Box::new(Diagnostic::error(
            SqlState::NULL_VALUE_NOT_ALLOWED,
            "jsonb subscript in assignment must not be null",
        )))
    })
}

pub(super) fn read(document: &ScalarValue, index: &ScalarValue) -> Result<ScalarValue, Error> {
    if index.is_null() {
        return Ok(ScalarValue::NULL);
    }
    if let Some(data) = document.packed_json(sql_types::Oid::JSONB) {
        let name = key(index)?;
        let node = json::postgres::jsonb::Node::root(data)
            .and_then(|root| root.at(&name))
            .map_err(|_| Error::InvalidText)?;
        return match node {
            Some(value) => Ok(ScalarValue::from_json_storage(
                sql_types::Oid::JSONB,
                value.to_bytes(),
            )?),
            None => Ok(ScalarValue::NULL),
        };
    }
    let Some(raw) = text(document)? else {
        return Ok(ScalarValue::NULL);
    };
    json::postgres::extract_path(raw, &[Some(key(index)?)], false)
        .map(|item| item.map_or(ScalarValue::NULL, postgres::text))
        .map_err(|_| Error::InvalidText)
}

pub(super) fn assign(
    document: &ScalarValue,
    indices: &[ScalarValue],
    replacement: &ScalarValue,
    max_bytes: usize,
) -> Result<ScalarValue, Error> {
    use json::postgres::AssignmentError::*;
    let array_root = indices
        .first()
        .is_some_and(|v| matches!(v.as_i64(), Ok(Some(_))));
    let keys = indices.iter().map(key).collect::<Result<Vec<_>, _>>()?;
    json::postgres::assign(
        text(document)?,
        array_root,
        &keys,
        text(replacement)?,
        max_bytes,
    )
    .map(postgres::text)
    .map_err(|e| {
        let diag = match e {
            InvalidIndex(i, v) => Diagnostic::error(
                SqlState::INVALID_TEXT_REPRESENTATION,
                format!(r#"path element at position {i} is not an integer: "{v}""#),
            ),
            OutOfRange(i, v) => Diagnostic::error(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("path element at position {i} is out of range: {v}"),
            ),
            Scalar => {
                let mut d = Diagnostic::error(
                    SqlState::INVALID_PARAMETER_VALUE,
                    "cannot replace existing key",
                );
                d.detail = Some(
                    "The path assumes key is a composite object, but it is a scalar value.".into(),
                );
                d
            }
            Limit => return Error::ProgramLimit,
            InvalidDocument => return Error::InvalidText,
        };
        Error::Function(Box::new(diag))
    })
}
