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

use crate::ddl_parallelism::ParallelHint;
use sql_parser::{CreateIndexSyntax, IndexColumnSyntax, IndexKind, Node, TableIndexSource, TableIndexSyntax};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IndexFlavor {
    Normal,
    Unique,
    Spatial,
    Fulltext,
    Vector,
    Multivalue,
    UniqueMultivalue,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexExpressionKind {
    Ordinary,
    CastArray,
    JsonQueryScalar,
    JsonQueryArray,
}

impl IndexExpressionKind {
    pub fn is_multivalue(self) -> bool {
        self != Self::Ordinary
    }

    pub fn index_flavor(self, flavor: IndexFlavor) -> IndexFlavor {
        match (self.is_multivalue(), flavor) {
            (true, IndexFlavor::Normal) => IndexFlavor::Multivalue,
            (true, IndexFlavor::Unique) => IndexFlavor::UniqueMultivalue,
            _ => flavor,
        }
    }
}

fn trim_index_expression(text: &[u8]) -> &[u8] {
    let non_space = |byte: &u8| !byte.is_ascii_whitespace() && *byte != b'\x0b';
    let start = text.iter().position(non_space).unwrap_or(text.len());
    let text = &text[start..];
    let length = text.iter().rposition(non_space).map_or(0, |end| end + 1);
    &text[..length]
}

fn index_function_arguments<'a>(expression: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    let (prefix, suffix) = expression.split_at_checked(name.len())?;
    if !prefix.eq_ignore_ascii_case(name) {
        return None;
    }
    trim_index_expression(suffix).strip_prefix(b"(")?.strip_suffix(b")")
}

fn contains_ascii_keyword(text: &[u8], keyword: &[u8]) -> bool {
    text.windows(keyword.len()).any(|part| part.eq_ignore_ascii_case(keyword))
}

fn ends_with_ascii_keyword(text: &[u8], keyword: &[u8]) -> bool {
    let text = trim_index_expression(text);
    text.len().checked_sub(keyword.len()).is_some_and(|start| text[start..].eq_ignore_ascii_case(keyword))
}

/// Classifies index key spelling and stored generated column definitions with
/// the same byte-oriented rules. Stored definitions have no syntax node.
pub fn classify_index_expression(expression: &[u8], max_bytes: usize) -> IndexExpressionKind {
    use IndexExpressionKind::*;
    if expression.len() > max_bytes {
        return Ordinary;
    }
    let expression = trim_index_expression(expression);
    if index_function_arguments(expression, b"cast").is_some_and(|arguments| {
        contains_ascii_keyword(arguments, b"as") && ends_with_ascii_keyword(arguments, b"array")
    }) {
        CastArray
    } else if let Some(arguments) = index_function_arguments(expression, b"json_query")
        .filter(|arguments| contains_ascii_keyword(arguments, b"asis"))
    {
        if ends_with_ascii_keyword(arguments, b"multivalue") {
            JsonQueryArray
        } else {
            JsonQueryScalar
        }
    } else {
        Ordinary
    }
}

pub struct IndexKeyExpression {
    pub kind: IndexExpressionKind,
    pub flavor: IndexFlavor,
}

pub struct ExplicitMultivalueDirection;

pub fn bind_index_key_expression(
    expression: &[u8],
    max_bytes: usize,
    flavor: IndexFlavor,
    explicit_direction: bool,
) -> Result<IndexKeyExpression, ExplicitMultivalueDirection> {
    let kind = classify_index_expression(expression, max_bytes);
    if kind.is_multivalue() && explicit_direction {
        Err(ExplicitMultivalueDirection)
    } else {
        Ok(IndexKeyExpression { kind, flavor: kind.index_flavor(flavor) })
    }
}

/// Builds the companion of a printed scalar expression within the generated
/// column definition's byte limit, which excludes the C string terminator.
fn multivalue_array_parts(scalar: &[u8], max_bytes: usize) -> Option<(&[u8], &[u8])> {
    let (_, prefix) = scalar.split_last()?;
    let suffix = b" multivalue)";
    let suffix_bytes = max_bytes.checked_sub(prefix.len())?.min(suffix.len());
    if let Some(terminator) = prefix.iter().position(|&byte| byte == 0) {
        return Some((&prefix[..terminator], &[]));
    }
    Some((prefix, &suffix[..suffix_bytes]))
}

pub fn multivalue_array_definition(scalar: &[u8], max_bytes: usize) -> Option<Vec<u8>> {
    let (prefix, suffix) = multivalue_array_parts(scalar, max_bytes)?;
    Some([prefix, suffix].concat())
}

pub fn matches_multivalue_array_definition(scalar: &[u8], array: &[u8], max_bytes: usize) -> bool {
    multivalue_array_parts(scalar, max_bytes).is_some_and(|(prefix, suffix)| {
        array.strip_prefix(prefix) == Some(suffix)
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IndexPlacement {
    Default,
    Local,
    Global,
}

pub struct IndexTable {
    pub database: Box<[u8]>,
    pub table: Box<[u8]>,
    pub partitioned: bool,
}

impl IndexPlacement {
    fn from_explicit_global(global: Option<bool>) -> Self {
        match global {
            Some(true) => Self::Global,
            Some(false) => Self::Local,
            None => Self::Default,
        }
    }

    fn is_global(self, has_partition: bool) -> bool {
        match self {
            Self::Default => has_partition,
            Self::Local => false,
            Self::Global => true,
        }
    }
}

pub(crate) fn index_capacity_exhausted(
    indexes: i64,
    index_limit: i64,
    auxiliary_tables: i64,
    auxiliary_limit: i64,
) -> bool {
    indexes >= index_limit || auxiliary_tables >= auxiliary_limit
}

pub enum GlobalIndexError {
    Fulltext,
    Multivalue,
    Vector,
    SpatialOnPartitionedTable,
}

#[derive(Clone, Copy)]
pub enum IndexStorage {
    NormalLocal,
    NormalGlobal,
    UniqueLocal,
    UniqueGlobal,
    HeapPrimary,
    SpatialLocal,
    SpatialGlobal,
    FulltextLocal,
    VectorLocal,
    MultivalueLocal,
    UniqueMultivalueLocal,
}

impl IndexStorage {
    fn bind(
        flavor: IndexFlavor,
        global: bool,
        table_partitioned: bool,
        heap_primary: bool,
    ) -> Result<Self, GlobalIndexError> {
        use IndexFlavor as Flavor;
        match (flavor, global) {
            (Flavor::Normal, false) => Ok(Self::NormalLocal),
            (Flavor::Normal, true) => Ok(Self::NormalGlobal),
            (Flavor::Unique, _) if heap_primary => Ok(Self::HeapPrimary),
            (Flavor::Unique, false) => Ok(Self::UniqueLocal),
            (Flavor::Unique, true) => Ok(Self::UniqueGlobal),
            (Flavor::Spatial, false) => Ok(Self::SpatialLocal),
            (Flavor::Spatial, true) if table_partitioned => Err(GlobalIndexError::SpatialOnPartitionedTable),
            (Flavor::Spatial, true) => Ok(Self::SpatialGlobal),
            (Flavor::Fulltext, false) => Ok(Self::FulltextLocal),
            (Flavor::Fulltext, true) => Err(GlobalIndexError::Fulltext),
            (Flavor::Vector, false) => Ok(Self::VectorLocal),
            (Flavor::Vector, true) => Err(GlobalIndexError::Vector),
            (Flavor::Multivalue, false) => Ok(Self::MultivalueLocal),
            (Flavor::UniqueMultivalue, false) => Ok(Self::UniqueMultivalueLocal),
            (Flavor::Multivalue | Flavor::UniqueMultivalue, true) => Err(GlobalIndexError::Multivalue),
        }
    }

    pub fn needs_inline_global_schema(self) -> bool {
        matches!(self, Self::NormalGlobal | Self::UniqueGlobal)
    }
}

pub enum InlinePrimaryKey {
    None,
    Table,
    Column {
        heap_organized: bool,
        has_heap_primary: bool,
    },
}

pub fn bind_inline_index(
    flavor: IndexFlavor,
    global: bool,
    table_partitioned: bool,
    primary: InlinePrimaryKey,
) -> Result<IndexStorage, GlobalIndexError> {
    let heap_primary = matches!(
        primary,
        InlinePrimaryKey::Table
            | InlinePrimaryKey::Column {
                heap_organized: true,
                has_heap_primary: false,
            }
    );
    IndexStorage::bind(flavor, global, table_partitioned, heap_primary)
}

pub struct TableIndexPlacement {
    pub global: bool,
    pub specified: bool,
    pub local_with_partition: bool,
}

impl TableIndexPlacement {
    pub const DEFAULT: Self = Self { global: false, specified: false, local_with_partition: false };

    pub(crate) fn bind(syntax: &TableIndexSyntax<'_>) -> Self {
        let placement = IndexPlacement::from_explicit_global(syntax.explicit_global());
        let has_partition = syntax.partition.is_some();
        Self {
            global: placement.is_global(has_partition),
            // An inline partition clause implies GLOBAL and records a specified scope.
            specified: placement != IndexPlacement::Default || has_partition,
            local_with_partition: placement == IndexPlacement::Local && has_partition,
        }
    }
}

pub(crate) fn bind_alter_index_storage(
    declared: IndexFlavor,
    effective: IndexFlavor,
    global: bool,
    table_partitioned: bool,
) -> Result<IndexStorage, GlobalIndexError> {
    use IndexFlavor::*;
    let storage_flavor = match (declared, effective) {
        (Unique, Multivalue | UniqueMultivalue) => UniqueMultivalue,
        (Unique, _) => Unique,
        (_, Spatial | Fulltext | Multivalue) => effective,
        _ => Normal,
    };
    IndexStorage::bind(storage_flavor, global, table_partitioned, false)
}

pub struct IndexLayout {
    pub storage: IndexStorage,
    pub global: bool,
    pub explicit_placement: bool,
}

pub enum IndexDefinitionError<E> {
    Semantic(E),
    QualifiedName,
    MultipleVectorColumns,
    GlobalFulltext,
    GlobalMultivalue,
    GlobalVector,
    GlobalSpatialOnPartitionedTable,
    GlobalWrongObject,
    VectorOnView,
}

#[derive(Clone, Copy)]
pub enum IndexFinalization<'a> {
    Partition(&'a Node),
    Existence(bool),
    InheritBlockSize,
    VectorMetadata,
    VectorEnvironment,
    CheckSupport,
    TableDependency,
    UdtDependencies,
}

pub struct GlobalIndexTarget {
    pub allow_system_ddl: bool,
    pub is_base_table: bool,
}

impl GlobalIndexTarget {
    fn allows_index(&self) -> bool {
        self.allow_system_ddl || self.is_base_table
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlobalIndexSchemaStep {
    CopyTable,
    CopyArgument,
    BindKeys,
    BuildColumns,
    PublishSchema,
}

pub fn build_global_index_schema<E>(
    mut apply: impl FnMut(GlobalIndexSchemaStep) -> Result<(), E>,
) -> Result<(), E> {
    use GlobalIndexSchemaStep::*;
    apply(CopyTable)?;
    apply(CopyArgument)?;
    apply(BindKeys)?;
    apply(BuildColumns)?;
    apply(PublishSchema)
}

pub trait IndexDefinitionService {
    type Error;

    fn target(&mut self) -> Result<IndexTable, Self::Error>;
    fn qualifier_matches(&mut self, qualifier: &[u8]) -> Result<bool, Self::Error>;
    fn name(&mut self, name: &[u8]) -> Result<(), Self::Error>;
    fn columns_and_options(&mut self) -> Result<IndexFlavor, Self::Error>;
    fn apply_layout(&mut self, layout: IndexLayout) -> Result<(), Self::Error>;
    fn global_target(&mut self) -> Result<GlobalIndexTarget, Self::Error>;
    fn build_global_schema(&mut self) -> Result<(), Self::Error>;
    fn apply_parallel_hint(&mut self, hint: ParallelHint) -> Result<(), Self::Error>;
    fn is_vector(&self) -> bool;
    fn is_view(&self) -> bool;
    fn finalize(&mut self, step: IndexFinalization<'_>) -> Result<(), Self::Error>;
}

pub struct CreateIndexCommand {
    pub target: IndexTable,
    pub if_not_exists: bool,
}

pub fn bind_create_index<S: IndexDefinitionService>(
    service: &mut S,
    syntax: &CreateIndexSyntax<'_>,
) -> Result<CreateIndexCommand, IndexDefinitionError<S::Error>> {
    use IndexDefinitionError::*;

    let target = service.target().map_err(Semantic)?;
    if let Some(qualifier) = syntax.name.database {
        if !service
            .qualifier_matches(qualifier.as_text())
            .map_err(Semantic)?
        {
            return Err(QualifiedName);
        }
    }
    service
        .name(syntax.name.table.as_text())
        .map_err(Semantic)?;
    if syntax.kind == IndexKind::Vector && syntax.columns().len() > 1 {
        return Err(MultipleVectorColumns);
    }

    let flavor = service.columns_and_options().map_err(Semantic)?;
    let placement = IndexPlacement::from_explicit_global(syntax.explicit_global());
    let global = placement.is_global(syntax.partition.is_some());
    let storage = IndexStorage::bind(flavor, global, target.partitioned, false)
        .map_err(|error| match error {
            GlobalIndexError::Fulltext => GlobalFulltext,
            GlobalIndexError::Multivalue => GlobalMultivalue,
            GlobalIndexError::Vector => GlobalVector,
            GlobalIndexError::SpatialOnPartitionedTable => GlobalSpatialOnPartitionedTable,
        })?;
    let layout = IndexLayout {
        storage,
        global,
        explicit_placement: placement != IndexPlacement::Default,
    };
    use IndexFinalization::*;
    service.apply_layout(layout).map_err(Semantic)?;
    if global {
        if !service.global_target().map_err(Semantic)?.allows_index() {
            return Err(GlobalWrongObject);
        }
        service.build_global_schema().map_err(Semantic)?;
    }
    if let Some(partition) = syntax.partition {
        service.finalize(Partition(partition)).map_err(Semantic)?;
    }
    service.finalize(Existence(syntax.if_not_exists)).map_err(Semantic)?;
    if !syntax.has_block_size() {
        service.finalize(InheritBlockSize).map_err(Semantic)?;
    }
    service.apply_parallel_hint(ParallelHint::bind(syntax.hints)).map_err(Semantic)?;
    if service.is_vector() {
        service.finalize(VectorMetadata).map_err(Semantic)?;
        if service.is_view() {
            return Err(VectorOnView);
        }
        service.finalize(VectorEnvironment).map_err(Semantic)?;
    }
    service.finalize(CheckSupport).map_err(Semantic)?;
    service.finalize(TableDependency).map_err(Semantic)?;
    service.finalize(UdtDependencies).map_err(Semantic)?;
    Ok(CreateIndexCommand {
        target,
        if_not_exists: syntax.if_not_exists,
    })
}

pub enum TableIndexError {
    InvalidSource,
    TooManyColumns,
    MultipleVectorColumns,
}

pub enum TableIndex<'a> {
    Explicit {
        syntax: TableIndexSyntax<'a>,
        columns: Vec<IndexColumnSyntax<'a>>,
        placement: TableIndexPlacement,
    },
    PrimaryKey(&'a [Node]),
    Column { name: &'a [u8], primary: bool },
}

impl<'a> TableIndex<'a> {
    pub fn bind(node: &'a Node, max_columns: usize) -> Result<Self, TableIndexError> {
        match node.table_index_source().ok_or(TableIndexError::InvalidSource)? {
            TableIndexSource::Explicit(syntax) => {
                let columns = syntax.columns();
                if columns.len() > max_columns {
                    return Err(TableIndexError::TooManyColumns);
                }
                if syntax.kind == IndexKind::Vector && columns.len() > 1 {
                    return Err(TableIndexError::MultipleVectorColumns);
                }
                let columns = columns.collect();
                let placement = TableIndexPlacement::bind(&syntax);
                Ok(Self::Explicit { syntax, columns, placement })
            }
            TableIndexSource::PrimaryKey(columns) => Ok(Self::PrimaryKey(columns)),
            TableIndexSource::Column { name, primary } => {
                Ok(Self::Column { name: name.as_text(), primary })
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum InlineIndexPreparationError<E> {
    Engine(E),
    LocalPartition,
}

pub(crate) trait InlineIndexPreparation {
    type Error;

    fn resolve_name(&mut self) -> Result<(), Self::Error>;
    fn apply_options(&mut self) -> Result<(), Self::Error>;
    fn generate_argument(&mut self) -> Result<bool, Self::Error>;
    fn apply_index_method(&mut self);
}

pub(crate) fn prepare_inline_index<P: InlineIndexPreparation>(
    writer: &mut P, declared: bool, local_partition: bool,
) -> Result<(), InlineIndexPreparationError<P::Error>> {
    use InlineIndexPreparationError::*;
    writer.resolve_name().map_err(Engine)?;
    if declared {
        writer.apply_options().map_err(Engine)?;
    }
    if local_partition {
        return Err(LocalPartition);
    }
    if writer.generate_argument().map_err(Engine)? {
        writer.apply_index_method();
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InlineIndexStorage {
    Ordinary,
    Vector,
    Fulltext,
    Multivalue,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InlineIndexStep {
    AssignArgument,
    ApplyPartition,
    RaiseLobThreshold,
    AppendVector,
    RememberVectorColumn,
    AppendFulltext,
    AppendMultivalue,
    AppendPartitionResult,
    AppendArgument,
}

pub(crate) trait InlineIndexMaterialization {
    type Error;

    fn apply(&mut self, step: InlineIndexStep) -> Result<(), Self::Error>;
    fn storage(&self) -> InlineIndexStorage;
    fn prepare_vector(&mut self) -> Result<bool, Self::Error>;
}

pub(crate) fn materialize_inline_index<M: InlineIndexMaterialization>(
    writer: &mut M, partitioned: bool,
) -> Result<(), M::Error> {
    use InlineIndexStep::*;
    writer.apply(AssignArgument)?;
    if partitioned {
        writer.apply(ApplyPartition)?;
    }
    match writer.storage() {
        InlineIndexStorage::Vector => {
            if writer.prepare_vector()? {
                writer.apply(RaiseLobThreshold)?;
            }
            writer.apply(AppendVector)?;
            writer.apply(RememberVectorColumn)
        }
        InlineIndexStorage::Fulltext => writer.apply(AppendFulltext),
        InlineIndexStorage::Multivalue => writer.apply(AppendMultivalue),
        InlineIndexStorage::Ordinary => {
            writer.apply(AppendPartitionResult)?;
            writer.apply(AppendArgument)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sql_parser::{parse, ParseMode, SqlMode, StackBounds};

    #[derive(Default)]
    struct IndexWriter {
        events: Vec<&'static str>,
        fail_at: Option<&'static str>,
        vector_view: bool,
        global_nonbase: bool,
    }

    impl IndexWriter {
        fn visit(&mut self, event: &'static str) -> Result<(), &'static str> {
            self.events.push(event);
            if self.fail_at == Some(event) { Err(event) } else { Ok(()) }
        }

        fn bind(&mut self, sql: &[u8]) -> Result<CreateIndexCommand, IndexDefinitionError<&'static str>> {
            let parsed = parse(sql, SqlMode::default(), ParseMode::Sql, StackBounds { low: 0, high: usize::MAX })
                .ok().unwrap();
            bind_create_index(self, &parsed.root().create_index().unwrap())
        }
    }

    impl IndexDefinitionService for IndexWriter {
        type Error = &'static str;

        fn target(&mut self) -> Result<IndexTable, Self::Error> {
            Ok(IndexTable { database: Box::from(&b"db"[..]), table: Box::from(&b"t"[..]), partitioned: false })
        }

        fn qualifier_matches(&mut self, _: &[u8]) -> Result<bool, Self::Error> {
            Ok(true)
        }

        fn name(&mut self, _: &[u8]) -> Result<(), Self::Error> {
            Ok(())
        }

        fn columns_and_options(&mut self) -> Result<IndexFlavor, Self::Error> {
            Ok(IndexFlavor::Normal)
        }

        fn apply_layout(&mut self, _: IndexLayout) -> Result<(), Self::Error> {
            self.visit("layout")
        }

        fn global_target(&mut self) -> Result<GlobalIndexTarget, Self::Error> {
            self.visit("global target")?;
            Ok(GlobalIndexTarget { allow_system_ddl: false, is_base_table: !self.global_nonbase })
        }

        fn build_global_schema(&mut self) -> Result<(), Self::Error> {
            self.visit("schema")
        }

        fn apply_parallel_hint(&mut self, _: ParallelHint) -> Result<(), Self::Error> {
            self.visit("hint")
        }

        fn is_vector(&self) -> bool {
            self.vector_view
        }

        fn is_view(&self) -> bool {
            self.vector_view
        }

        fn finalize(&mut self, step: IndexFinalization<'_>) -> Result<(), Self::Error> {
            self.visit(match step {
                IndexFinalization::Partition(_) => "partition",
                IndexFinalization::Existence(true) => "if not exists",
                IndexFinalization::Existence(false) => "existence",
                IndexFinalization::InheritBlockSize => "inherit block size",
                IndexFinalization::VectorMetadata => "vector metadata",
                IndexFinalization::VectorEnvironment => "vector environment",
                IndexFinalization::CheckSupport => "check support",
                IndexFinalization::TableDependency => "table dependency",
                IndexFinalization::UdtDependencies => "udt dependencies",
            })
        }
    }

    #[test]
    fn standalone_index_finalizes_schema_before_partition_and_dependencies() {
        let sql = b"CREATE INDEX IF NOT EXISTS ix ON t(a) GLOBAL PARTITION BY HASH(a) PARTITIONS 2";
        let mut writer = IndexWriter::default();
        assert!(writer.bind(sql).ok().unwrap().if_not_exists);
        assert_eq!(writer.events, [
            "layout", "global target", "schema", "partition", "if not exists", "inherit block size", "hint",
            "check support", "table dependency", "udt dependencies",
        ]);
        let mut writer = IndexWriter { fail_at: Some("schema"), ..Default::default() };
        assert!(matches!(writer.bind(sql), Err(IndexDefinitionError::Semantic("schema"))));
        assert_eq!(writer.events, ["layout", "global target", "schema"]);
        let mut writer = IndexWriter { global_nonbase: true, ..Default::default() };
        assert!(matches!(writer.bind(sql), Err(IndexDefinitionError::GlobalWrongObject)));
        assert_eq!(writer.events, ["layout", "global target"]);
    }

    #[test]
    fn global_index_schema_is_published_only_after_building_bound_columns() {
        use GlobalIndexSchemaStep::*;
        let expected = [CopyTable, CopyArgument, BindKeys, BuildColumns, PublishSchema];
        for (index, failed) in expected.into_iter().enumerate() {
            let mut stages = Vec::new();
            let result = build_global_index_schema(|stage| {
                stages.push(stage);
                if stage == failed { Err(stage) } else { Ok(()) }
            });
            assert_eq!(result, Err(failed));
            assert_eq!(stages, expected[..=index]);
        }
    }

    #[test]
    fn standalone_vector_preserves_metadata_error_before_view_rejection() {
        let sql = b"CREATE VECTOR INDEX ix ON t(v)";
        let mut writer = IndexWriter { vector_view: true, fail_at: Some("vector metadata"), ..Default::default() };
        assert!(matches!(writer.bind(sql), Err(IndexDefinitionError::Semantic("vector metadata"))));
        assert_eq!(writer.events, ["layout", "existence", "inherit block size", "hint", "vector metadata"]);
        writer.fail_at = None;
        writer.events.clear();
        assert!(matches!(writer.bind(sql), Err(IndexDefinitionError::VectorOnView)));
        assert_eq!(writer.events, ["layout", "existence", "inherit block size", "hint", "vector metadata"]);
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum InlineEvent {
        Name,
        Options,
        Generate,
        Method,
        PrepareVector,
        Apply(InlineIndexStep),
    }

    struct InlineWriter {
        events: Vec<InlineEvent>,
        failure: Option<InlineEvent>,
        override_method: bool,
        storage: InlineIndexStorage,
        raise_lob_threshold: bool,
    }

    impl InlineWriter {
        fn new(storage: InlineIndexStorage) -> Self {
            Self {
                events: Vec::new(),
                failure: None,
                override_method: false,
                storage,
                raise_lob_threshold: false,
            }
        }

        fn visit(&mut self, event: InlineEvent) -> Result<(), InlineEvent> {
            self.events.push(event);
            if self.failure == Some(event) { Err(event) } else { Ok(()) }
        }
    }

    impl InlineIndexPreparation for InlineWriter {
        type Error = InlineEvent;

        fn resolve_name(&mut self) -> Result<(), InlineEvent> {
            self.visit(InlineEvent::Name)
        }

        fn apply_options(&mut self) -> Result<(), InlineEvent> {
            self.visit(InlineEvent::Options)
        }

        fn generate_argument(&mut self) -> Result<bool, InlineEvent> {
            self.visit(InlineEvent::Generate)?;
            Ok(self.override_method)
        }

        fn apply_index_method(&mut self) {
            self.events.push(InlineEvent::Method);
        }
    }

    impl InlineIndexMaterialization for InlineWriter {
        type Error = InlineEvent;

        fn apply(&mut self, step: InlineIndexStep) -> Result<(), InlineEvent> {
            self.visit(InlineEvent::Apply(step))
        }

        fn storage(&self) -> InlineIndexStorage {
            self.storage
        }

        fn prepare_vector(&mut self) -> Result<bool, InlineEvent> {
            self.visit(InlineEvent::PrepareVector)?;
            Ok(self.raise_lob_threshold)
        }
    }

    #[test]
    fn inline_index_preparation_resolves_options_before_local_partition_rejection() {
        use InlineEvent::*;
        use InlineIndexPreparationError::*;

        let mut writer = InlineWriter::new(InlineIndexStorage::Ordinary);
        writer.failure = Some(Options);
        assert_eq!(prepare_inline_index(&mut writer, true, true), Err(Engine(Options)));
        assert_eq!(writer.events, [Name, Options]);

        writer.failure = None;
        writer.events.clear();
        assert_eq!(prepare_inline_index(&mut writer, true, true), Err(LocalPartition));
        assert_eq!(writer.events, [Name, Options]);

        writer.events.clear();
        writer.override_method = true;
        assert_eq!(prepare_inline_index(&mut writer, false, false), Ok(()));
        assert_eq!(writer.events, [Name, Generate, Method]);
    }

    #[test]
    fn inline_index_materialization_checks_partition_before_appending_arguments() {
        use InlineEvent::*;
        use InlineIndexStep::*;
        let mut writer = InlineWriter::new(InlineIndexStorage::Ordinary);
        writer.failure = Some(Apply(ApplyPartition));
        assert_eq!(materialize_inline_index(&mut writer, true), Err(Apply(ApplyPartition)));
        assert_eq!(writer.events, [Apply(AssignArgument), Apply(ApplyPartition)]);

        writer.failure = None;
        writer.events.clear();
        assert_eq!(materialize_inline_index(&mut writer, true), Ok(()));
        assert_eq!(writer.events, [
            Apply(AssignArgument), Apply(ApplyPartition), Apply(AppendPartitionResult), Apply(AppendArgument),
        ]);

        for (storage, step) in [
            (InlineIndexStorage::Fulltext, AppendFulltext),
            (InlineIndexStorage::Multivalue, AppendMultivalue),
        ] {
            let mut writer = InlineWriter::new(storage);
            assert_eq!(materialize_inline_index(&mut writer, false), Ok(()));
            assert_eq!(writer.events, [Apply(AssignArgument), Apply(step)]);
        }
    }

    #[test]
    fn vector_materialization_remembers_the_column_after_successful_append() {
        use InlineEvent::*;
        use InlineIndexStep::*;
        let mut writer = InlineWriter::new(InlineIndexStorage::Vector);
        writer.raise_lob_threshold = true;
        writer.failure = Some(Apply(AppendVector));
        assert_eq!(materialize_inline_index(&mut writer, false), Err(Apply(AppendVector)));
        assert_eq!(writer.events, [
            Apply(AssignArgument), PrepareVector, Apply(RaiseLobThreshold), Apply(AppendVector),
        ]);

        writer.failure = None;
        writer.events.clear();
        writer.raise_lob_threshold = false;
        assert_eq!(materialize_inline_index(&mut writer, false), Ok(()));
        assert_eq!(writer.events, [
            Apply(AssignArgument), PrepareVector, Apply(AppendVector), Apply(RememberVectorColumn),
        ]);
    }

    #[test]
    fn alter_implicit_unique_keeps_its_scope_and_multivalue_flavor() {
        assert!(matches!(
            bind_alter_index_storage(IndexFlavor::Unique, IndexFlavor::Normal, true, false),
            Ok(IndexStorage::UniqueGlobal)
        ));
        assert!(matches!(
            bind_alter_index_storage(IndexFlavor::Unique, IndexFlavor::Multivalue, false, false),
            Ok(IndexStorage::UniqueMultivalueLocal)
        ));
        assert!(matches!(
            bind_alter_index_storage(IndexFlavor::Normal, IndexFlavor::Multivalue, true, false),
            Err(GlobalIndexError::Multivalue)
        ));
    }

    #[test]
    fn generated_multivalue_column_roles_use_the_stored_spelling() {
        let scalar = b"json_query(j, '$.tags' RETURNING UNSIGNED ASIS)";
        let array = b" \x0bJSON_QUERY(j, '$.tags' RETURNING UNSIGNED ASIS MULTIVALUE )\r\n";

        assert_eq!(classify_index_expression(scalar, scalar.len()), IndexExpressionKind::JsonQueryScalar);
        assert_eq!(classify_index_expression(array, array.len()), IndexExpressionKind::JsonQueryArray);
        assert_eq!(classify_index_expression(array, array.len() - 1), IndexExpressionKind::Ordinary);
        assert_eq!(classify_index_expression(b"json_query(j, '$.tags')", 100), IndexExpressionKind::Ordinary);
    }

    #[test]
    fn array_cast_promotes_unique_keys_and_rejects_explicit_direction() {
        let expression = b"CaSt (j AS UNSIGNED array )";

        assert!(matches!(bind_index_key_expression(expression, 100, IndexFlavor::Unique, false),
            Ok(IndexKeyExpression { flavor: IndexFlavor::UniqueMultivalue, kind: IndexExpressionKind::CastArray })));
        assert!(matches!(bind_index_key_expression(expression, 100, IndexFlavor::Unique, true),
            Err(ExplicitMultivalueDirection)));
    }

    #[test]
    fn generated_array_companion_uses_the_scalar_definition_and_byte_limit() {
        let scalar = b"json_query(j,'$.tags' ASIS)";
        let expected: &[u8] = b"json_query(j,'$.tags' ASIS multivalue)";
        assert_eq!(multivalue_array_definition(scalar, 128).as_deref(), Some(expected));
        assert_eq!(multivalue_array_definition(scalar, expected.len() - 1).as_deref(),
            Some(&expected[..expected.len() - 1]));
        assert_eq!(multivalue_array_definition(scalar, scalar.len() - 2), None);
        assert!(matches_multivalue_array_definition(scalar, expected, 128));
        assert!(!matches_multivalue_array_definition(scalar, b"json_query(j,'$.keys' ASIS multivalue)", 128));
    }

    #[test]
    fn column_primary_uses_heap_storage_only_before_an_existing_heap_primary() {
        let first = InlinePrimaryKey::Column { heap_organized: true, has_heap_primary: false };
        let following = InlinePrimaryKey::Column { heap_organized: true, has_heap_primary: true };
        assert!(matches!(
            bind_inline_index(IndexFlavor::Unique, false, false, first),
            Ok(IndexStorage::HeapPrimary)
        ));
        assert!(matches!(
            bind_inline_index(IndexFlavor::Unique, false, false, following),
            Ok(IndexStorage::UniqueLocal)
        ));
    }

    #[test]
    fn spatial_global_requires_an_unpartitioned_table() {
        assert!(matches!(
            IndexStorage::bind(IndexFlavor::Spatial, false, true, false),
            Ok(IndexStorage::SpatialLocal)
        ));
        assert!(matches!(
            IndexStorage::bind(IndexFlavor::Spatial, true, false, false),
            Ok(IndexStorage::SpatialGlobal)
        ));
        assert!(matches!(
            IndexStorage::bind(IndexFlavor::Spatial, true, true, false),
            Err(GlobalIndexError::SpatialOnPartitionedTable)
        ));
    }
}
