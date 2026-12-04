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

use std::collections::hash_map::Entry;
use std::collections::HashMap;

use crate::check_constraint::{CheckConstraint, CheckError};
use crate::database_definition::{DatabaseEncoding, EncodingKind, EncodingLookupResult, EncodingOption};
use crate::ddl_parallelism::ParallelHint;
use crate::foreign_key::ForeignKeyDeclaration;
use crate::index_definition::{TableIndex, TableIndexError};
use crate::partition_definition::PartitionDefinition;
use crate::{scalar_table_option, storage_chunk};
use crate::table_copy::TableName;
use crate::table_storage::{self, KeyLayout, Storage};
use sql_parser::{DatabaseOption, Node, NodeKind, TablePrimaryKey, TableNameSyntax, TableOrganization, TableSelectMode};

#[derive(Clone, Copy)]
pub enum InsertMode {
    Insert,
    IgnoreDuplicates,
    ReplaceDuplicates,
}

pub enum TableCreationBindError<E> {
    Compiler(E),
    ColumnName(ColumnNameError, Box<[u8]>),
    Check(CheckError<E>),
    Index(TableIndexError),
    UnknownEncoding(EncodingKind, Box<[u8]>),
    CollationMismatch,
    MissingEncodingFact,
    MissingColumns,
    InvalidPartition,
    ProtectedDatabase,
    TemporaryPartitioned,
    Temporary,
    Query(QueryAdmissionError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QueryAdmissionError {
    Parameters,
    NotInitialized,
}

pub(crate) struct QueryEnvironment {
    pub has_parameters: bool,
    pub prepare_protocol: bool,
    pub initialized: bool,
}

impl QueryEnvironment {
    fn admit(self) -> Result<(), QueryAdmissionError> {
        if self.has_parameters && !self.prepare_protocol {
            Err(QueryAdmissionError::Parameters)
        } else if !self.initialized {
            Err(QueryAdmissionError::NotInitialized)
        } else {
            Ok(())
        }
    }
}

pub struct TableCreation {
    pub name: TableName,
    pub if_not_exists: bool,
    pub query: Option<InsertMode>,
}

pub struct DefinitionTarget {
    pub name: TableName,
    pub protected: bool,
}

pub(crate) trait BaseSchemaCatalog {
    type Error;

    fn prepare_partition_schema(&mut self) -> Result<(), Self::Error>;
    fn admit_check_names(&mut self) -> Result<(), Self::Error>;
    fn reserve_identities(&mut self, count: usize) -> Result<(), Self::Error>;
    fn install_table_identity(&mut self) -> Result<(), Self::Error>;
    fn install_constraint(&mut self, slot: usize) -> Result<(), Self::Error>;
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum BaseSchemaError<E> {
    ExplicitIdentity,
    Catalog(E),
}

pub(crate) fn generate_base_schema<C: BaseSchemaCatalog>(
    catalog: &mut C,
    has_explicit_identity: bool,
    constraints: usize,
) -> Result<(), BaseSchemaError<C::Error>> {
    use BaseSchemaError::*;

    if has_explicit_identity {
        return Err(ExplicitIdentity);
    }
    catalog.prepare_partition_schema().map_err(Catalog)?;
    catalog.admit_check_names().map_err(Catalog)?;
    catalog.reserve_identities(constraints + 1).map_err(Catalog)?;
    catalog.install_table_identity().map_err(Catalog)?;
    for slot in 0..constraints {
        catalog.install_constraint(slot).map_err(Catalog)?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum ColumnPass {
    All,
    Declared,
    AfterQuery,
}

pub struct PlannedColumn<'a> {
    pub name: &'a [u8],
    pub declaration: &'a Node,
}

#[derive(Clone, Copy)]
pub enum ColumnNameError {
    TooMany,
    Invalid,
    InvalidByte,
    TooLong,
    Duplicate,
}

pub(crate) struct ColumnNameCollation {
    pub character_count: fn(&[u8]) -> usize,
    pub hash: fn(&[u8]) -> u64,
    pub equal: fn(&[u8], &[u8]) -> bool,
}

pub(crate) enum ColumnNames {
    Declared { max_columns: usize },
    Projection,
}

struct ColumnNameBucket<'a> {
    first: &'a [u8],
    collisions: Vec<&'a [u8]>,
}

pub(crate) fn validate_column_names<'a>(
    names: impl Iterator<Item = &'a [u8]>,
    source: ColumnNames,
    max_length: usize,
    collation: ColumnNameCollation,
) -> Result<(), (usize, ColumnNameError)> {
    let mut seen = HashMap::<u64, ColumnNameBucket<'_>>::new();
    for (index, name) in names.enumerate() {
        let length = match source {
            ColumnNames::Declared { max_columns } => {
                if index > max_columns {
                    return Err((index, ColumnNameError::TooMany));
                }
                if name.contains(&0xff) {
                    return Err((index, ColumnNameError::InvalidByte));
                }
                if name.is_empty() || name.ends_with(b" ") {
                    return Err((index, ColumnNameError::Invalid));
                }
                (collation.character_count)(name)
            }
            ColumnNames::Projection => name.len(),
        };
        if length > max_length {
            return Err((index, ColumnNameError::TooLong));
        }
        match seen.entry((collation.hash)(name)) {
            Entry::Vacant(slot) => {
                slot.insert(ColumnNameBucket { first: name, collisions: Vec::new() });
            }
            Entry::Occupied(mut slot) => {
                let bucket = slot.get_mut();
                if (collation.equal)(bucket.first, name)
                    || bucket.collisions.iter().any(|previous| (collation.equal)(previous, name))
                {
                    return Err((index, ColumnNameError::Duplicate));
                }
                bucket.collisions.push(name);
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub enum TableElementEffect {
    Column(usize),
    PrimaryKey(usize),
    Index,
    ForeignKey,
    Invalid,
}

pub struct TableElementPlan<'a> {
    pub has_declarations: bool,
    pub query_columns: bool,
    pub columns: Vec<PlannedColumn<'a>>,
    pub primary_keys: Vec<TablePrimaryKey<'a>>,
    pub effects: Vec<(usize, TableElementEffect)>,
}

impl<'a> TableElementPlan<'a> {
    fn bind(elements: &'a [Node], pass: ColumnPass) -> Self {
        let mut plan = Self {
            has_declarations: !elements.is_empty(),
            query_columns: matches!(pass, ColumnPass::AfterQuery),
            columns: Vec::new(),
            primary_keys: Vec::new(),
            effects: Vec::new(),
        };
        for (position, node) in elements.iter().enumerate() {
            let effect = if let Some(column) = node.as_column_definition() {
                if plan.query_columns {
                    continue;
                }
                let index = plan.columns.len();
                let name = sql_parser::name_parts(column.name).last().map_or(&[][..], Node::as_text);
                plan.columns.push(PlannedColumn { name, declaration: node });
                TableElementEffect::Column(index)
            } else if matches!(pass, ColumnPass::Declared) {
                continue;
            } else if let Some(key) = node.table_primary_key() {
                let index = plan.primary_keys.len();
                plan.primary_keys.push(key);
                TableElementEffect::PrimaryKey(index)
            } else {
                match node.kind() {
                    NodeKind::Index => TableElementEffect::Index,
                    NodeKind::ForeignKey => TableElementEffect::ForeignKey,
                    NodeKind::CheckConstraint => continue,
                    _ => TableElementEffect::Invalid,
                }
            };
            plan.effects.push((position, effect));
        }
        plan
    }
}

pub(crate) trait TableDefinitionCompiler {
    type Error;

    fn target(&mut self, name: TableNameSyntax<'_>) -> Result<DefinitionTarget, Self::Error>;
    fn initialize(&mut self, target: &TableName) -> Result<(), Self::Error>;
    fn encoding_options(&mut self, options: &[EncodingOption<'_>]) -> Vec<EncodingLookupResult>;
    fn database_encoding(&mut self) -> Result<DatabaseEncoding, Self::Error>;
    fn column_name_limits(&self) -> (usize, usize);
    fn column_name_collation(&self) -> ColumnNameCollation;
    fn apply_element_plan(
        &mut self,
        plan: TableElementPlan<'_>,
        target: &TableName,
        organization: TableOrganization,
        encoding: DatabaseEncoding,
        indexes: &mut Vec<usize>,
    ) -> Result<(), Self::Error>;
    fn query_environment(&self) -> QueryEnvironment;
    fn compile_select(&mut self, query: &Node, specified_columns: bool) -> Result<(), Self::Error>;
    fn project_select(&mut self) -> Result<(), Self::Error>;
    fn has_physical_primary(&self) -> bool;
    fn begin_options(&mut self, encoding: DatabaseEncoding, layout: KeyLayout)
        -> Result<(scalar_table_option::Context, storage_chunk::Limits), Self::Error>;
    fn apply_scalar_option(&mut self, bound: scalar_table_option::Binding<'_>) -> Result<(), Self::Error>;
    fn apply_json_storage(&mut self, bound: storage_chunk::JsonStorage<'_>) -> Result<(), Self::Error>;
    fn storage_facts(&self) -> Result<table_storage::Facts, Self::Error>;
    fn apply_storage(&mut self, storage: Storage<'_>) -> Result<(), Self::Error>;
    fn bind_partition(&mut self, partition: Option<&PartitionDefinition<'_>>) -> Result<(), Self::Error>;
    fn complete_schema(&mut self, if_not_exists: bool, add_tablet_sequence: bool) -> Result<(), Self::Error>;
    fn begin_indexes(&mut self) -> usize;
    fn apply_index(&mut self, index: &TableIndex<'_>) -> Result<(), Self::Error>;
    fn finish_indexes(&mut self, validate: bool) -> Result<(), Self::Error>;
    fn apply_foreign_key(&mut self, key: &ForeignKeyDeclaration<'_>) -> Result<(), Self::Error>;
    fn existing_check_names(&self) -> Vec<Box<[u8]>>;
    fn generate_check_name(&mut self) -> Result<Box<[u8]>, Self::Error>;
    fn apply_check(&mut self, check: &CheckConstraint<'_>) -> Result<(), Self::Error>;
    fn retain_partition_expressions(&mut self) -> Result<(), Self::Error>;
    fn apply_parallel_hint(&mut self, hint: ParallelHint) -> Result<(), Self::Error>;
}

fn table_encoding<C: TableDefinitionCompiler>(
    options: &[Node],
    compiler: &mut C,
) -> Result<DatabaseEncoding, TableCreationBindError<C::Error>> {
    use TableCreationBindError::*;
    let mut selected = Vec::with_capacity(2);
    let mut have_charset = false;
    let mut have_collation = false;
    for option in options.iter().filter_map(Node::table_encoding_option) {
        let (kind, name) = match option {
            DatabaseOption::Charset(name) if !have_charset => {
                have_charset = true;
                (EncodingKind::Charset, name)
            }
            DatabaseOption::Collation(name) if !have_collation => {
                have_collation = true;
                (EncodingKind::Collation, name)
            }
            _ => continue,
        };
        selected.push(EncodingOption { kind, text: name.as_text().trim_ascii(), span: name.span() });
        if have_charset && have_collation {
            break;
        }
    }
    if selected.is_empty() {
        return compiler.database_encoding().map_err(Compiler);
    }
    let facts = compiler.encoding_options(&selected);
    if facts.len() != selected.len() {
        return Err(MissingEncodingFact);
    }
    let mut charset = None;
    let mut collation = None;
    let mut unsupported = false;
    for (option, fact) in selected.into_iter().zip(facts) {
        let encoding = match fact {
            EncodingLookupResult::Unknown => return Err(UnknownEncoding(option.kind, option.text.into())),
            EncodingLookupResult::Unsupported => {
                unsupported = true;
                continue;
            }
            EncodingLookupResult::Available(encoding) => encoding,
        };
        match option.kind {
            EncodingKind::Charset => charset = Some(encoding),
            EncodingKind::Collation => collation = Some(encoding),
        }
    }
    if unsupported {
        return Err(CollationMismatch);
    }
    match (charset, collation) {
        (Some(cs), Some(co)) if cs.charset != co.charset => Err(CollationMismatch),
        (_, Some(co)) => Ok(co),
        (Some(cs), None) => Ok(cs),
        (None, None) => Err(MissingEncodingFact),
    }
}

fn bind_indexes<C: TableDefinitionCompiler>(
    elements: &[Node],
    positions: Vec<usize>,
    compiler: &mut C,
) -> Result<(), TableCreationBindError<C::Error>> {
    use TableCreationBindError::{Compiler, Index};
    let max_columns = compiler.begin_indexes();
    let result = positions.into_iter().try_for_each(|position| {
        let node = elements.get(position).ok_or(Index(TableIndexError::InvalidSource))?;
        let index = TableIndex::bind(node, max_columns).map_err(Index)?;
        compiler.apply_index(&index).map_err(Compiler)
    });
    let finished = compiler.finish_indexes(result.is_ok()).map_err(Compiler);
    result.and(finished)
}

impl TableCreation {
    pub(crate) fn bind<'a, C: TableDefinitionCompiler>(
        statement: &'a Node,
        compiler: &mut C,
        compressors: impl Iterator<Item = &'a [u8]> + Clone,
    ) -> Result<Option<Self>, TableCreationBindError<C::Error>> {
        use TableCreationBindError::*;

        let Some(syntax) = statement.create_table() else {
            return Ok(None);
        };
        if syntax.temporary {
            return Err(if syntax.partition.is_some() {
                TemporaryPartitioned
            } else {
                Temporary
            });
        }
        let target = compiler.target(syntax.name).map_err(Compiler)?;
        if target.protected {
            return Err(ProtectedDatabase);
        }
        compiler.initialize(&target.name).map_err(Compiler)?;
        let encoding = table_encoding(syntax.options, compiler)?;
        if syntax.query.is_none() && syntax.elements.is_empty() {
            return Err(MissingColumns);
        }
        let organization = syntax.options.iter().rev().find_map(Node::table_organization)
            .unwrap_or_else(|| {
                if config::config::default_table_organization().eq_ignore_ascii_case("heap") {
                    TableOrganization::Heap
                } else {
                    TableOrganization::Index
                }
            });
        let pass = if syntax.query.is_some() { ColumnPass::Declared } else { ColumnPass::All };
        let plan = TableElementPlan::bind(syntax.elements, pass);
        if !plan.columns.is_empty() {
            let (max_columns, max_length) = compiler.column_name_limits();
            validate_column_names(
                plan.columns.iter().map(|column| column.name),
                ColumnNames::Declared { max_columns },
                max_length,
                compiler.column_name_collation(),
            ).map_err(|(index, error)| ColumnName(error, Box::from(plan.columns[index].name)))?;
        }
        let mut indexes = Vec::new();
        compiler.apply_element_plan(plan, &target.name, organization, encoding, &mut indexes)
            .map_err(Compiler)?;
        let insert = if let Some(query) = syntax.query {
            let insert = match query.insert_mode {
                TableSelectMode::Ignore => InsertMode::IgnoreDuplicates,
                TableSelectMode::Replace => InsertMode::ReplaceDuplicates,
                _ => InsertMode::Insert,
            };
            compiler.query_environment().admit().map_err(Query)?;
            compiler.compile_select(query.statement, !syntax.elements.is_empty()).map_err(Compiler)?;
            compiler.project_select().map_err(Compiler)?;
            compiler
                .apply_element_plan(
                    TableElementPlan::bind(syntax.elements, ColumnPass::AfterQuery),
                    &target.name, organization, encoding, &mut indexes,
                )
                .map_err(Compiler)?;
            Some(insert)
        } else {
            None
        };
        let layout = KeyLayout::for_create(organization, compiler.has_physical_primary());
        let (option_context, chunk_limits) = compiler.begin_options(encoding, layout).map_err(Compiler)?;
        for option in syntax.options {
            if matches!(option.kind(), NodeKind::TableCharset | NodeKind::Collation | NodeKind::Organization) {
                continue;
            }
            if let Some(storage) = storage_chunk::bind_json_storage(option, chunk_limits) {
                compiler.apply_json_storage(storage).map_err(Compiler)?;
            } else {
                let bound = scalar_table_option::bind(option, option_context, compressors.clone());
                compiler.apply_scalar_option(bound).map_err(Compiler)?;
            }
        }
        let storage = Storage::resolve(compiler.storage_facts().map_err(Compiler)?, compressors);
        compiler.apply_storage(storage).map_err(Compiler)?;
        let partition = match syntax.partition {
            Some(node) => Some(PartitionDefinition::bind(node, config::config::max_partition_num())
                .ok_or(InvalidPartition)?),
            None => None,
        };
        compiler.bind_partition(partition.as_ref()).map_err(Compiler)?;
        compiler
            .complete_schema(syntax.if_not_exists, layout.needs_tablet_sequence())
            .map_err(Compiler)?;
        bind_indexes(syntax.elements, indexes, compiler)?;
        for syntax in syntax.elements.iter().filter_map(Node::foreign_key) {
            let key = ForeignKeyDeclaration::bind(syntax);
            compiler.apply_foreign_key(&key).map_err(Compiler)?;
        }
        let mut checks = syntax.elements.iter().filter_map(Node::check_constraint).peekable();
        if checks.peek().is_some() {
            let mut names = compiler.existing_check_names();
            for syntax in checks {
                let check = CheckConstraint::bind(syntax, names.iter().map(Box::as_ref), || {
                    compiler.generate_check_name()
                }).map_err(Check)?;
                compiler.apply_check(&check).map_err(Compiler)?;
                names.push(check.name);
            }
        }
        compiler.retain_partition_expressions().map_err(Compiler)?;
        if insert.is_some() {
            compiler.apply_parallel_hint(ParallelHint::bind(syntax.hints)).map_err(Compiler)?;
        }
        Ok(Some(Self {
            name: target.name,
            if_not_exists: syntax.if_not_exists,
            query: insert,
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
    struct BaseCatalog {
        calls: Vec<&'static str>,
        reject_names: bool,
    }

    impl BaseSchemaCatalog for BaseCatalog {
        type Error = &'static str;

        fn prepare_partition_schema(&mut self) -> Result<(), Self::Error> {
            self.calls.push("format");
            Ok(())
        }

        fn admit_check_names(&mut self) -> Result<(), Self::Error> {
            self.calls.push("admit");
            if self.reject_names { Err("CHECK name") } else { Ok(()) }
        }

        fn reserve_identities(&mut self, count: usize) -> Result<(), Self::Error> {
            assert_eq!(count, 3);
            self.calls.push("reserve");
            Ok(())
        }

        fn install_table_identity(&mut self) -> Result<(), Self::Error> {
            self.calls.push("table ID");
            Ok(())
        }

        fn install_constraint(&mut self, slot: usize) -> Result<(), Self::Error> {
            self.calls.push(["first CHECK", "second CHECK"][slot]);
            Ok(())
        }
    }

    #[test]
    fn create_base_admits_checks_before_reserving_or_installing_identities() {
        let mut catalog = BaseCatalog { reject_names: true, ..BaseCatalog::default() };
        assert_eq!(generate_base_schema(&mut catalog, true, 2), Err(BaseSchemaError::ExplicitIdentity));
        assert!(catalog.calls.is_empty());
        assert_eq!(generate_base_schema(&mut catalog, false, 2), Err(BaseSchemaError::Catalog("CHECK name")));
        assert_eq!(catalog.calls, ["format", "admit"]);

        let mut catalog = BaseCatalog::default();
        assert_eq!(generate_base_schema(&mut catalog, false, 2), Ok(()));
        assert_eq!(catalog.calls, ["format", "admit", "reserve", "table ID", "first CHECK", "second CHECK"]);
    }

    #[test]
    fn ctas_checks_parameter_protocol_before_resolver_state() {
        let check = |has_parameters, prepare_protocol, initialized| {
            QueryEnvironment { has_parameters, prepare_protocol, initialized }.admit()
        };
        assert_eq!(check(true, false, true), Err(QueryAdmissionError::Parameters));
        assert_eq!(check(true, false, false), Err(QueryAdmissionError::Parameters));
        assert_eq!(check(true, true, false), Err(QueryAdmissionError::NotInitialized));
        assert_eq!(check(false, false, false), Err(QueryAdmissionError::NotInitialized));
        assert_eq!(check(true, true, true), Ok(()));
        assert_eq!(check(false, false, true), Ok(()));
    }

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
            name: TableName {
                database: Box::default(),
                table: Box::default(),
            },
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
