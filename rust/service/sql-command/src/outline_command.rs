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

use sql_parser::{Node, OutlineMutation, OutlineSyntaxSource, TableNameSyntax};

pub struct OutlineName {
    pub database: Box<[u8]>,
    pub name: Box<[u8]>,
}

pub trait OutlineCatalog {
    type Error;

    fn resolve_name(&mut self, name: TableNameSyntax<'_>) -> Result<OutlineName, Self::Error>;
    fn bind_query(&mut self, node: &Node) -> Result<(), Self::Error>;
    fn original_sql(&mut self, node: &Node) -> Result<Box<[u8]>, Self::Error>;
}

pub enum OutlineBindError<E> {
    Catalog(E),
    InvalidHint,
}

pub enum OutlineSource {
    Query {
        sql: Box<[u8]>,
        target: Option<Box<[u8]>>,
    },
    SqlId {
        id: Box<[u8]>,
        hint: Box<[u8]>,
    },
}

pub enum OutlineChange {
    Create {
        replace: bool,
        source: OutlineSource,
    },
    Alter {
        source: OutlineSource,
    },
    Drop,
}

pub struct OutlineCommand {
    pub name: OutlineName,
    pub format: bool,
    pub change: OutlineChange,
}

impl OutlineCommand {
    pub fn bind<C: OutlineCatalog>(
        statement: &Node,
        catalog: &mut C,
    ) -> Result<Option<Self>, OutlineBindError<C::Error>> {
        use OutlineBindError::*;

        let Some(syntax) = statement.outline_command() else {
            return Ok(None);
        };
        let name = catalog.resolve_name(syntax.name).map_err(Catalog)?;
        let change = match syntax.mutation {
            OutlineMutation::Create { replace, source } => OutlineChange::Create {
                replace,
                source: OutlineSource::bind(source, catalog)?,
            },
            OutlineMutation::Alter { source } => OutlineChange::Alter {
                source: OutlineSource::bind(source, catalog)?,
            },
            OutlineMutation::Drop => OutlineChange::Drop,
        };
        Ok(Some(Self {
            name,
            format: syntax.format,
            change,
        }))
    }

    pub fn execute<S: OutlineService>(
        &self,
        service: &mut S,
    ) -> Result<(), OutlineExecutionError<S::Error>> {
        use OutlineExecutionError::*;

        match &self.change {
            OutlineChange::Create { replace, source } => {
                let content = source.prepare(self.format, service)?;
                service.release_schema(true).map_err(Service)?;
                service
                    .create(&self.name, self.format, *replace, content)
                    .map_err(Service)
            }
            OutlineChange::Alter { source } => {
                let content = source.prepare(self.format, service)?;
                if content.hint.is_empty() {
                    return Err(EmptyAlter);
                }
                service.release_schema(true).map_err(Service)?;
                service
                    .alter(&self.name, self.format, content)
                    .map_err(Service)
            }
            OutlineChange::Drop => {
                service.release_schema(false).map_err(Service)?;
                service.drop(&self.name, self.format).map_err(Service)
            }
        }
    }
}

impl OutlineSource {
    fn bind<C: OutlineCatalog>(
        syntax: OutlineSyntaxSource<'_>,
        catalog: &mut C,
    ) -> Result<Self, OutlineBindError<C::Error>> {
        use OutlineBindError::*;

        match syntax {
            OutlineSyntaxSource::Query { statement, target } => {
                catalog.bind_query(statement).map_err(Catalog)?;
                let sql = catalog.original_sql(statement).map_err(Catalog)?;
                let target = target
                    .map(|node| catalog.original_sql(node))
                    .transpose()
                    .map_err(Catalog)?;
                Ok(Self::Query { sql, target })
            }
            OutlineSyntaxSource::SqlId { id, hint, valid } => {
                if !valid {
                    return Err(InvalidHint);
                }
                Ok(Self::SqlId {
                    id: id.into(),
                    hint: catalog.original_sql(hint).map_err(Catalog)?,
                })
            }
        }
    }

    fn prepare<S: OutlineService>(
        &self,
        format: bool,
        service: &mut S,
    ) -> Result<OutlineContent<'_>, OutlineExecutionError<S::Error>> {
        use OutlineExecutionError::*;

        match self {
            Self::Query { sql, target } => {
                let source = service.signature(sql, format, true).map_err(Service)?;
                if source.parameter {
                    return Err(ParameterInSource);
                }
                let hint = service.render().map_err(Service)?;
                let target = target.as_deref().filter(|target| !target.is_empty());
                let signature = if let Some(target) = target {
                    let comparable = service.signature(target, format, true).map_err(Service)?;
                    if comparable.text != source.text || comparable.parameter {
                        return Err(SignatureMismatch);
                    }
                    service
                        .signature(target, format, false)
                        .map_err(Service)?
                        .text
                } else {
                    source.text
                };
                Ok(OutlineContent {
                    sql,
                    target: target.unwrap_or_default(),
                    id: &[],
                    hint: hint.into(),
                    signature,
                })
            }
            Self::SqlId { id, hint } => Ok(OutlineContent {
                sql: &[],
                target: &[],
                id,
                hint: hint.as_ref().into(),
                signature: Box::default(),
            }),
        }
    }
}

pub struct OutlineContent<'a> {
    pub sql: &'a [u8],
    pub target: &'a [u8],
    pub id: &'a [u8],
    pub hint: std::borrow::Cow<'a, [u8]>,
    pub signature: Box<[u8]>,
}

pub struct Signature {
    pub text: Box<[u8]>,
    pub parameter: bool,
}

pub enum OutlineExecutionError<E> {
    Service(E),
    ParameterInSource,
    SignatureMismatch,
    EmptyAlter,
}

pub trait OutlineService {
    type Error;

    fn signature(
        &mut self,
        sql: &[u8],
        format: bool,
        filter_hints: bool,
    ) -> Result<Signature, Self::Error>;
    fn render(&mut self) -> Result<Vec<u8>, Self::Error>;
    fn release_schema(&mut self, retained: bool) -> Result<(), Self::Error>;
    fn create(
        &mut self,
        name: &OutlineName,
        format: bool,
        replace: bool,
        content: OutlineContent<'_>,
    ) -> Result<(), Self::Error>;
    fn alter(
        &mut self,
        name: &OutlineName,
        format: bool,
        content: OutlineContent<'_>,
    ) -> Result<(), Self::Error>;
    fn drop(&mut self, name: &OutlineName, format: bool) -> Result<(), Self::Error>;
}
