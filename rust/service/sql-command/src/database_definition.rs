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

use sql_parser::{DatabaseDefinitionSyntax, DatabaseOption, Span};

#[derive(Clone, Copy)]
pub enum EncodingKind {
    Charset,
    Collation,
}

#[derive(Clone, Copy)]
pub struct DatabaseEncoding {
    pub charset: u16,
    pub collation: u16,
}

pub enum EncodingLookupResult {
    Unknown,
    Unsupported,
    Available(DatabaseEncoding),
}

#[derive(Clone, Copy)]
pub struct EncodingOption<'a> {
    pub kind: EncodingKind,
    pub text: &'a [u8],
    pub span: Span,
}

pub enum DefinitionError<E> {
    Catalog(E),
    MissingFacts,
    UnknownEncoding {
        kind: EncodingKind,
        name: Box<[u8]>,
        span: Span,
    },
    ConflictingCharsets {
        previous: u16,
        next: u16,
        span: Span,
    },
    CollationMismatch {
        span: Span,
    },
}

pub trait DefinitionCatalog {
    type Error;
    fn definition_name(
        &mut self,
        name: Option<&[u8]>,
        existing: bool,
    ) -> Result<Box<[u8]>, Self::Error>;
    fn encoding_options(
        &mut self,
        options: &[EncodingOption<'_>],
    ) -> Vec<Result<Option<DatabaseEncoding>, Self::Error>>;
    fn server_encoding(&mut self) -> Result<DatabaseEncoding, Self::Error>;
}

pub enum DatabaseDefinition {
    Create {
        name: Box<[u8]>,
        if_not_exists: bool,
        encoding: DatabaseEncoding,
        read_only: bool,
    },
    Alter {
        name: Box<[u8]>,
        encoding: Option<DatabaseEncoding>,
        read_only: Option<bool>,
    },
}

pub trait DefinitionService {
    type Error;

    fn create_database(
        &mut self,
        name: &[u8],
        if_not_exists: bool,
        encoding: DatabaseEncoding,
        read_only: bool,
    ) -> Result<(), Self::Error>;

    fn alter_database(
        &mut self,
        name: &[u8],
        encoding: Option<DatabaseEncoding>,
        read_only: Option<bool>,
    ) -> Result<(), Self::Error>;

    fn current_database_is(&mut self, name: &[u8]) -> bool;
    fn update_session_encoding(&mut self, encoding: DatabaseEncoding) -> Result<(), Self::Error>;
}

impl DatabaseDefinition {
    pub fn bind<C: DefinitionCatalog>(
        syntax: DatabaseDefinitionSyntax<'_>,
        catalog: &mut C,
    ) -> Result<Self, DefinitionError<C::Error>> {
        let (name, create) = match syntax {
            DatabaseDefinitionSyntax::Create {
                name,
                if_not_exists,
                ..
            } => (Some(name), Some(if_not_exists)),
            DatabaseDefinitionSyntax::Alter { name, .. } => (name, None),
        };
        let name = catalog
            .definition_name(name, create.is_none())
            .map_err(DefinitionError::Catalog)?;
        let mut read_only = None;
        let mut options = Vec::new();
        for option in syntax.options() {
            match option {
                DatabaseOption::ReadOnly(value) => read_only = Some(value),
                DatabaseOption::Charset(node) => options.push(EncodingOption {
                    kind: EncodingKind::Charset,
                    text: node.as_text(),
                    span: node.span(),
                }),
                DatabaseOption::Collation(node) => options.push(EncodingOption {
                    kind: EncodingKind::Collation,
                    text: node.as_text(),
                    span: node.span(),
                }),
            }
        }
        let facts = catalog.encoding_options(&options);
        if facts.len() != options.len() {
            return Err(DefinitionError::MissingFacts);
        }
        let mut encoding: Option<DatabaseEncoding> = None;
        for (option, fact) in options.into_iter().zip(facts) {
            let next = fact.map_err(DefinitionError::Catalog)?.ok_or_else(|| {
                DefinitionError::UnknownEncoding {
                    kind: option.kind,
                    name: option.text.into(),
                    span: option.span,
                }
            })?;
            if let Some(previous) = encoding.filter(|previous| previous.charset != next.charset) {
                return Err(match option.kind {
                    EncodingKind::Charset => DefinitionError::ConflictingCharsets {
                        previous: previous.charset,
                        next: next.charset,
                        span: option.span,
                    },
                    EncodingKind::Collation => {
                        DefinitionError::CollationMismatch { span: option.span }
                    }
                });
            }
            encoding = Some(next);
        }

        match create {
            Some(if_not_exists) => Ok(Self::Create {
                name,
                if_not_exists,
                encoding: match encoding {
                    Some(encoding) => encoding,
                    None => catalog
                        .server_encoding()
                        .map_err(DefinitionError::Catalog)?,
                },
                read_only: read_only.unwrap_or(false),
            }),
            None => Ok(Self::Alter {
                name,
                encoding,
                read_only,
            }),
        }
    }

    pub fn name(&self) -> &[u8] {
        match self {
            Self::Create { name, .. } | Self::Alter { name, .. } => name,
        }
    }

    pub fn execute<S: DefinitionService>(&self, service: &mut S) -> Result<Option<i64>, S::Error> {
        match self {
            Self::Create {
                name,
                if_not_exists,
                encoding,
                read_only,
            } => {
                service.create_database(name, *if_not_exists, *encoding, *read_only)?;
                Ok(Some(1))
            }
            Self::Alter {
                name,
                encoding,
                read_only,
            } => {
                service.alter_database(name, *encoding, *read_only)?;
                if let Some(encoding) = encoding.filter(|_| service.current_database_is(name)) {
                    service.update_session_encoding(encoding)?;
                }
                Ok(None)
            }
        }
    }
}
