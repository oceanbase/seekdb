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

use sql_parser::{LiteralKind, LoadDuplicate, Node};

pub enum LoadPaths<'sql> {
    Client,
    ServerFiles(Vec<&'sql [u8]>),
    ServerPattern(&'sql [u8]),
}

pub struct BoundLoadSource<'sql> {
    pub filename: &'sql [u8],
    pub paths: LoadPaths<'sql>,
    pub duplicate: LoadDuplicate,
    pub skip_rows: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum LoadSourceError<E> {
    InvalidStatement,
    InvalidRowCount,
    LocalDisabled,
    MultipleClientFiles,
    MissingFile,
    Session(E),
}

impl<'sql> BoundLoadSource<'sql> {
    pub fn bind<E>(
        statement: &'sql Node,
        local_access: impl FnOnce() -> Result<bool, E>,
    ) -> Result<Self, LoadSourceError<E>> {
        let source = statement.load_source().ok_or(LoadSourceError::InvalidStatement)?;
        let skip_rows = match source.skip {
            None => 0,
            Some(node) => {
                let literal = node.literal().filter(|value| matches!(value.kind, LiteralKind::Integer | LiteralKind::Unsigned))
                    .ok_or(LoadSourceError::InvalidRowCount)?;
                i64::try_from(literal.integer).unwrap_or(0)
            }
        };
        let filename = source.filename;
        let paths = if source.local {
            if !local_access().map_err(LoadSourceError::Session)? { return Err(LoadSourceError::LocalDisabled); }
            if filename.contains(&b',') { return Err(LoadSourceError::MultipleClientFiles); }
            LoadPaths::Client
        } else if filename.iter().any(|byte| b"?*[]".contains(byte)) {
            LoadPaths::ServerPattern(trim_spaces(filename))
        } else {
            let paths: Vec<_> = filename.split(|byte| *byte == b',').map(trim_spaces)
                .filter(|path| !path.is_empty()).collect();
            if paths.is_empty() { return Err(LoadSourceError::MissingFile); }
            LoadPaths::ServerFiles(paths)
        };
        let duplicate = if source.local && source.duplicate == LoadDuplicate::Stop {
            LoadDuplicate::Ignore
        } else {
            source.duplicate
        };
        Ok(Self { filename, paths, duplicate, skip_rows })
    }
}

fn trim_spaces(bytes: &[u8]) -> &[u8] {
    let start = bytes.iter().position(|byte| *byte != b' ').unwrap_or(bytes.len());
    let end = bytes.iter().rposition(|byte| *byte != b' ').map_or(start, |i| i + 1);
    &bytes[start..end]
}
