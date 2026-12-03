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
}

pub trait IndexDefinitionService {
    type Error;

    fn target(&mut self) -> Result<IndexTable, Self::Error>;
    fn qualifier_matches(&mut self, qualifier: &[u8]) -> Result<bool, Self::Error>;
    fn name(&mut self, name: &[u8]) -> Result<(), Self::Error>;
    fn columns_and_options(&mut self) -> Result<IndexFlavor, Self::Error>;
    fn build(&mut self, layout: IndexLayout, inherit_block_size: bool, hint: ParallelHint)
        -> Result<(), Self::Error>;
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
    service
        .build(layout, !syntax.has_block_size(), ParallelHint::bind(syntax.hints))
        .map_err(Semantic)?;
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

#[cfg(test)]
mod tests {
    use super::*;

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
