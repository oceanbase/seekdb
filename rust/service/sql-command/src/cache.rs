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

use sql_parser::{CacheKind, CacheSelector, CacheSyntax, Node};

pub struct CacheLimits {
    pub sql_id: usize,
    pub key_value_name: usize,
}

pub trait CacheCatalog {
    type Error;

    fn limits(&self, needs_session: bool) -> Result<CacheLimits, Self::Error>;
    fn namespace(&self, name: &[u8]) -> Result<u32, Self::Error>;
    fn schema_id(&self, syntax: &Node) -> Result<u64, Self::Error>;
    fn databases(&self, names: &[&[u8]]) -> Result<Vec<u64>, Self::Error>;
}

#[derive(Debug)]
pub enum CacheCommand {
    Plans(Option<CacheQuery>),
    Procedures(Option<ProcedureFilter>),
    PreparedStatements,
    Library(Option<u32>),
    KeyValue(Option<Box<[u8]>>),
    DagWarnings,
}

#[derive(Debug)]
pub struct CacheQuery {
    sql_id: Box<[u8]>,
    databases: Vec<u64>,
}

#[derive(Debug)]
pub enum ProcedureFilter {
    Sql(CacheQuery),
    Schema { schema_id: u64, databases: Vec<u64> },
}

pub enum CacheEviction<'a> {
    Plans,
    PlanSql {
        database: Option<u64>,
        sql_id: &'a [u8],
    },
    Procedures,
    ProcedureSql {
        database: Option<u64>,
        sql_id: &'a [u8],
    },
    ProcedureSchema {
        database: Option<u64>,
        schema_id: u64,
    },
    ProceduresInDatabase(u64),
    PreparedStatements,
    Library(Option<u32>),
    KeyValue(Option<&'a [u8]>),
    DagWarnings,
}

pub trait CacheService {
    type Error;
    fn evict(&mut self, operation: CacheEviction<'_>) -> Result<(), Self::Error>;
}

pub enum BindError<E> {
    Catalog(E),
    NamespaceScope,
    FilterScope,
    DatabaseScope,
    InvalidSqlId,
    EmptyCacheName,
    CacheNameTooLong,
}

fn database_names(list: &[u8]) -> Vec<&[u8]> {
    let mut names = list.split(|byte| *byte == b',').peekable();
    let mut databases = Vec::new();
    while let Some(name) = names.next() {
        let name = if names.peek().is_some() {
            trim_space(name)
        } else {
            // The final database is consumed as-is by the SQL command.
            name
        };
        if !name.is_empty() {
            databases.push(name);
        }
    }
    databases
}

fn trim_space(name: &[u8]) -> &[u8] {
    let space = |byte: &u8| byte.is_ascii_whitespace() || *byte == 0x0b;
    let first = name
        .iter()
        .position(|byte| !space(byte))
        .unwrap_or(name.len());
    let last = name
        .iter()
        .rposition(|byte| !space(byte))
        .map_or(first, |index| index + 1);
    &name[first..last]
}

impl CacheCommand {
    pub fn bind<C: CacheCatalog>(
        node: &Node,
        catalog: &C,
    ) -> Result<Option<Self>, BindError<C::Error>> {
        let Some(syntax) = node.cache_command() else {
            return Ok(None);
        };
        let command = match syntax {
            CacheSyntax::DagWarnings => Self::DagWarnings,
            CacheSyntax::KeyValue(None) => Self::KeyValue(None),
            CacheSyntax::KeyValue(Some(name)) => {
                let capacity = catalog
                    .limits(false)
                    .map_err(BindError::Catalog)?
                    .key_value_name;
                if name.is_empty() {
                    return Err(BindError::EmptyCacheName);
                }
                if name.len() > capacity {
                    return Err(BindError::CacheNameTooLong);
                }
                let name = name.split(|byte| *byte == 0).next().unwrap_or_default();
                Self::KeyValue((!name.is_empty()).then(|| Box::from(name)))
            }
            CacheSyntax::Sql {
                cache,
                namespace,
                selector,
                databases,
            } => {
                return Self::bind_sql(cache, namespace, selector, databases, catalog).map(Some);
            }
        };
        Ok(Some(command))
    }

    fn bind_sql<C: CacheCatalog>(
        cache: CacheKind,
        namespace: Option<&[u8]>,
        selector: CacheSelector<'_>,
        databases: Option<&[u8]>,
        catalog: &C,
    ) -> Result<Self, BindError<C::Error>> {
        let limits = catalog.limits(true).map_err(BindError::Catalog)?;
        let namespace = match namespace {
            None => None,
            Some(name) if cache == CacheKind::Library => {
                Some(catalog.namespace(name).map_err(BindError::Catalog)?)
            }
            Some(_) => return Err(BindError::NamespaceScope),
        };
        let fine_grained = !matches!(selector, CacheSelector::All);
        if fine_grained && !matches!(cache, CacheKind::Plan | CacheKind::Procedure) {
            return Err(BindError::FilterScope);
        }
        let (sql_id, schema_id) = match selector {
            CacheSelector::All => (b"".as_slice(), None),
            CacheSelector::SqlId(id) if id.len() > limits.sql_id => {
                return Err(BindError::InvalidSqlId);
            }
            CacheSelector::SqlId(id) => (id, None),
            CacheSelector::SchemaId(value) => {
                let id = catalog.schema_id(value).map_err(BindError::Catalog)?;
                (b"".as_slice(), (id != u64::MAX).then_some(id))
            }
        };
        let names = if fine_grained {
            databases.map_or_else(Vec::new, database_names)
        } else {
            Vec::new()
        };
        let database_ids = catalog.databases(&names).map_err(BindError::Catalog)?;
        if !fine_grained && databases.is_some() {
            return Err(BindError::DatabaseScope);
        }
        let query = CacheQuery {
            sql_id: sql_id.into(),
            databases: database_ids,
        };
        let command = match cache {
            CacheKind::Plan => Self::Plans(fine_grained.then_some(query)),
            CacheKind::Procedure => Self::Procedures(if let Some(schema_id) = schema_id {
                Some(ProcedureFilter::Schema {
                    schema_id,
                    databases: query.databases,
                })
            } else {
                fine_grained.then_some(ProcedureFilter::Sql(query))
            }),
            CacheKind::PreparedStatement => Self::PreparedStatements,
            CacheKind::Library => Self::Library(namespace),
            _ => unreachable!("validated cache kind"),
        };
        Ok(command)
    }

    pub fn execute<S: CacheService>(&self, service: &mut S) -> Result<(), S::Error> {
        use CacheEviction as Evict;
        let operation = match self {
            Self::Plans(None) => Evict::Plans,
            Self::Plans(Some(query)) => {
                return in_databases(&query.databases, |database| {
                    service.evict(Evict::PlanSql {
                        database,
                        sql_id: &query.sql_id,
                    })
                });
            }
            Self::Procedures(None) => Evict::Procedures,
            Self::Procedures(Some(ProcedureFilter::Sql(query))) => {
                return in_databases(&query.databases, |database| {
                    service.evict(match database {
                        Some(id) if query.sql_id.is_empty() => Evict::ProceduresInDatabase(id),
                        _ => Evict::ProcedureSql {
                            database,
                            sql_id: &query.sql_id,
                        },
                    })
                });
            }
            Self::Procedures(Some(ProcedureFilter::Schema {
                schema_id,
                databases,
            })) => {
                return in_databases(databases, |database| {
                    service.evict(Evict::ProcedureSchema {
                        database,
                        schema_id: *schema_id,
                    })
                });
            }
            Self::PreparedStatements => Evict::PreparedStatements,
            Self::Library(namespace) => Evict::Library(*namespace),
            Self::KeyValue(name) => Evict::KeyValue(name.as_deref()),
            Self::DagWarnings => Evict::DagWarnings,
        };
        service.evict(operation)
    }
}

fn in_databases<E>(
    databases: &[u64],
    mut evict: impl FnMut(Option<u64>) -> Result<(), E>,
) -> Result<(), E> {
    if databases.is_empty() {
        evict(None)?;
    }
    for &database in databases {
        evict(Some(database))?;
    }
    Ok(())
}
