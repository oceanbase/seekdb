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

use sql_parser::{Node, TableSelectMode};

#[derive(Clone, Copy)]
pub enum InsertMode {
    Insert,
    IgnoreDuplicates,
    ReplaceDuplicates,
}

pub enum TableCreationBindError {
    TemporaryPartitioned,
    Temporary,
}

pub struct TableCreation {
    pub if_not_exists: bool,
    pub query: Option<InsertMode>,
}

impl TableCreation {
    pub fn bind(statement: &Node) -> Result<Option<Self>, TableCreationBindError> {
        let Some(syntax) = statement.create_table() else {
            return Ok(None);
        };
        if syntax.temporary {
            return Err(if syntax.partition.is_some() {
                TableCreationBindError::TemporaryPartitioned
            } else {
                TableCreationBindError::Temporary
            });
        }
        let query = syntax.query.map(|query| match query.insert_mode {
            TableSelectMode::Ignore => InsertMode::IgnoreDuplicates,
            TableSelectMode::Replace => InsertMode::ReplaceDuplicates,
            _ => InsertMode::Insert,
        });
        Ok(Some(Self {
            if_not_exists: syntax.if_not_exists,
            query,
        }))
    }
}

pub struct PublishedTable {
    pub id: Option<u64>,
    pub schema_version: Option<i64>,
    pub did_nothing: bool,
}

pub enum PublishError<E> {
    Busy,
    Service(E),
}

pub enum CreationError<E> {
    Catalog(E),
    MissingSchemaVersion,
}

#[derive(Clone, Copy)]
pub struct StagingIdentity {
    pub session: u32,
    pub timestamp_us: i64,
}

pub trait CreateTableService {
    type Error;

    fn prepare_table(&mut self) -> Result<(), Self::Error>;
    fn release_schema(&mut self) -> Result<(), Self::Error>;
    fn create(&mut self) -> Result<PublishedTable, Self::Error>;

    fn begin_staging(&mut self) -> Result<StagingIdentity, Self::Error>;
    fn prepare_staging(&mut self, name: &[u8]) -> Result<(), Self::Error>;
    fn refresh_schema(&mut self, schema_version: i64) -> Result<(), Self::Error>;
    fn populate(&mut self) -> Result<i64, Self::Error>;
    fn before_publish(&mut self);
    fn publish(&mut self) -> Result<(), PublishError<Self::Error>>;
    fn recheck_retry(&mut self) -> Result<(), Self::Error>;
    fn cleanup_staging(&mut self);
    fn is_duplicate_table(&self, error: &Self::Error) -> bool;
    fn set_affected_rows(&mut self, rows: i64);
    fn record_staging(&mut self, result: &Result<(), CreationError<Self::Error>>);
    fn restore_query(&mut self) -> Result<(), Self::Error>;
}

impl TableCreation {
    pub fn execute<S: CreateTableService>(
        &self,
        service: &mut S,
    ) -> Result<(), CreationError<S::Error>> {
        use CreationError::Catalog;
        service.prepare_table().map_err(Catalog)?;
        if self.query.is_none() {
            service.release_schema().map_err(Catalog)?;
            service.create().map_err(Catalog)?;
            return Ok(());
        }
        let identity = service.begin_staging().map_err(Catalog)?;
        let name = format!("__ctas_{}_{}", identity.session, identity.timestamp_us);
        let result = self.stage_and_publish(service, name.as_bytes());
        service.record_staging(&result);
        result.and_then(|()| service.restore_query().map_err(Catalog))
    }

    fn stage_and_publish<S: CreateTableService>(
        &self,
        service: &mut S,
        name: &[u8],
    ) -> Result<(), CreationError<S::Error>> {
        use CreationError::Catalog;
        service.prepare_staging(name).map_err(Catalog)?;
        service.release_schema().map_err(Catalog)?;
        let created = service.create().map_err(Catalog)?;
        if created.id.is_none() || created.did_nothing {
            return Ok(());
        }
        let populated = created
            .schema_version
            .ok_or(CreationError::MissingSchemaVersion)
            .and_then(|version| service.refresh_schema(version).map_err(Catalog))
            .and_then(|()| service.populate().map_err(Catalog));
        service.before_publish();
        let result = populated.and_then(|rows| loop {
            match service.publish() {
                Ok(()) => {
                    service.set_affected_rows(rows);
                    return Ok(());
                }
                Err(PublishError::Busy) => service.recheck_retry().map_err(Catalog)?,
                Err(PublishError::Service(error)) => {
                    return Err(Catalog(error));
                }
            }
        });
        if result.is_err() {
            service.cleanup_staging();
            if self.if_not_exists
                && matches!(&result, Err(Catalog(error)) if service.is_duplicate_table(error))
            {
                return Ok(());
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct StagingService {
        interrupted: bool,
        published: bool,
        dropped: bool,
        affected_rows: Option<i64>,
        restored_query: bool,
        attempts: u32,
    }

    impl CreateTableService for StagingService {
        type Error = &'static str;

        fn prepare_table(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }

        fn release_schema(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }

        fn create(&mut self) -> Result<PublishedTable, Self::Error> {
            Ok(PublishedTable {
                id: Some(5),
                schema_version: Some(12),
                did_nothing: false,
            })
        }

        fn begin_staging(&mut self) -> Result<StagingIdentity, Self::Error> {
            Ok(StagingIdentity {
                session: 4,
                timestamp_us: 9,
            })
        }

        fn prepare_staging(&mut self, name: &[u8]) -> Result<(), Self::Error> {
            assert_eq!(name, b"__ctas_4_9");
            Ok(())
        }

        fn refresh_schema(&mut self, schema_version: i64) -> Result<(), Self::Error> {
            assert_eq!(schema_version, 12);
            Ok(())
        }

        fn populate(&mut self) -> Result<i64, Self::Error> {
            Ok(3)
        }

        fn before_publish(&mut self) {}

        fn publish(&mut self) -> Result<(), PublishError<Self::Error>> {
            self.attempts += 1;
            if self.attempts == 1 {
                Err(PublishError::Busy)
            } else {
                self.published = true;
                Ok(())
            }
        }

        fn recheck_retry(&mut self) -> Result<(), Self::Error> {
            if self.interrupted {
                Err("interrupted")
            } else {
                Ok(())
            }
        }

        fn cleanup_staging(&mut self) {
            self.dropped = true;
        }

        fn is_duplicate_table(&self, error: &Self::Error) -> bool {
            *error == "already exists"
        }

        fn set_affected_rows(&mut self, rows: i64) {
            self.affected_rows = Some(rows);
        }

        fn record_staging(&mut self, _: &Result<(), CreationError<Self::Error>>) {}

        fn restore_query(&mut self) -> Result<(), Self::Error> {
            self.restored_query = true;
            Ok(())
        }
    }

    #[test]
    fn ctas_retries_a_busy_publish_and_drops_its_staging_table_if_interrupted() {
        let create = TableCreation {
            if_not_exists: false,
            query: Some(InsertMode::Insert),
        };
        let mut successful = StagingService::default();
        assert!(create.execute(&mut successful).is_ok());
        assert!(successful.published);
        assert_eq!(successful.affected_rows, Some(3));
        assert!(successful.restored_query);
        assert!(!successful.dropped);

        let mut interrupted = StagingService {
            interrupted: true,
            ..StagingService::default()
        };
        assert!(matches!(
            create.execute(&mut interrupted),
            Err(CreationError::Catalog("interrupted"))
        ));
        assert_eq!(interrupted.attempts, 1);
        assert!(!interrupted.published);
        assert_eq!(interrupted.affected_rows, None);
        assert!(interrupted.dropped);
    }
}
