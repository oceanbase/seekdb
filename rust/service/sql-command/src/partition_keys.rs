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

use crate::partition_values::{ColumnType, Family, ResolvedExpressionFacts};

#[derive(Clone, Copy)]
pub enum Level {
    Partition,
    Subpartition,
}

#[derive(Clone, Copy)]
pub(crate) enum AlterKeyTable {
    Primary,
    Index(usize),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AlterKeyError<E> {
    Catalog(E),
    GlobalIndexTypeChange,
}

pub(crate) trait AlterKeyCatalog {
    type Error;

    fn same_type(&self) -> Result<bool, Self::Error>;
    fn index_count(&mut self) -> Result<usize, Self::Error>;
    fn read_table(&mut self, table: AlterKeyTable) -> Result<bool, Self::Error>;
    fn retain_table(&mut self) -> Result<(), Self::Error>;
    fn find_column(&mut self, slot: usize) -> bool;
    fn is_key(&self, level: Level) -> Result<bool, Self::Error>;
    fn global_index(&self) -> bool;
    fn validate(&mut self, level: Level) -> Result<(), Self::Error>;
}

pub(crate) fn validate_altered_partition_keys<C: AlterKeyCatalog>(
    catalog: &mut C,
) -> Result<(), AlterKeyError<C::Error>> {
    use AlterKeyError::{Catalog, GlobalIndexTypeChange};

    let same_type = catalog.same_type().map_err(Catalog)?;
    let mut retained = 0;
    if catalog.read_table(AlterKeyTable::Primary).map_err(Catalog)? {
        catalog.retain_table().map_err(Catalog)?;
        retained += 1;
    }
    let indexes = catalog.index_count().map_err(Catalog)?;
    for slot in 0..indexes {
        if catalog.read_table(AlterKeyTable::Index(slot)).map_err(Catalog)? {
            catalog.retain_table().map_err(Catalog)?;
            retained += 1;
        }
    }
    for slot in 0..retained {
        if !catalog.find_column(slot) {
            continue;
        }
        let level = if catalog.is_key(Level::Partition).map_err(Catalog)? {
            Level::Partition
        } else if catalog.is_key(Level::Subpartition).map_err(Catalog)? {
            Level::Subpartition
        } else {
            continue;
        };
        if !same_type && catalog.global_index() {
            return Err(GlobalIndexTypeChange);
        }
        catalog.validate(level).map_err(Catalog)?;
    }
    Ok(())
}

pub(crate) enum AlterKeyNode {
    Column { matches: bool },
    Children(usize),
}

pub(crate) trait AlterKeyExpression {
    type Error;

    fn node(&self) -> AlterKeyNode;
    fn apply_column(&mut self) -> Result<(), Self::Error>;
    fn enter(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn leave(&mut self);
}

pub(crate) fn rebind_altered_key<E: AlterKeyExpression>(expression: &mut E) -> Result<(), E::Error> {
    use AlterKeyNode::{Children, Column};

    let mut parents = Vec::new();
    loop {
        match expression.node() {
            Column { matches: true } => expression.apply_column()?,
            Column { matches: false } | Children(0) => (),
            Children(count) => {
                expression.enter(0)?;
                parents.push(1..count);
                continue;
            }
        }
        loop {
            let Some(siblings) = parents.last_mut() else {
                return Ok(());
            };
            expression.leave();
            if let Some(slot) = siblings.next() {
                expression.enter(slot)?;
                break;
            }
            parents.pop();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyExpressionMode {
    Key,
    Expression,
    Other,
}

pub(crate) struct KeyReferenceFacts {
    pub system_function: bool,
    pub pl_reference: bool,
    pub qualified: bool,
    pub column_reference: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum KeyExpressionError<E> {
    Engine(E),
    Subquery,
    Constant,
    Udf,
    InList,
    Fulltext,
    PlReference,
    QualifiedColumn(usize),
    MissingColumn(usize),
    DuplicateColumn(usize),
    InvalidReference,
}

pub(crate) trait KeyExpressionBinding {
    type Error;

    fn reference(&self, slot: usize) -> KeyReferenceFacts;
    fn replace_system_function(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn column_matches(&self, reference: usize, bound: usize) -> bool;
    fn lookup_column(&mut self, slot: usize) -> bool;
    fn write_column(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn reuse_column(&mut self, reference: usize, bound: usize) -> Result<(), Self::Error>;
    fn validate(&mut self) -> Result<(), Self::Error>;
    fn formalize(&mut self) -> Result<(), Self::Error>;
}

pub(crate) fn bind_key_expression<B: KeyExpressionBinding>(
    binder: &mut B,
    facts: &ResolvedExpressionFacts,
    mode: KeyExpressionMode,
) -> Result<(), KeyExpressionError<B::Error>> {
    use KeyExpressionError::*;

    if facts.has_subquery {
        return Err(Subquery);
    }
    if facts.references == 0 {
        return Err(Constant);
    }
    if facts.has_udf {
        return Err(Udf);
    }
    if facts.has_in_list {
        return Err(InList);
    }
    if facts.has_fulltext {
        return Err(Fulltext);
    }

    let mut bound_columns = 0;
    for slot in 0..facts.references {
        let reference = binder.reference(slot);
        if reference.system_function {
            binder.replace_system_function(slot).map_err(Engine)?;
        } else if reference.pl_reference {
            return Err(PlReference);
        } else if reference.qualified {
            return Err(QualifiedColumn(slot));
        } else if !reference.column_reference {
            return Err(InvalidReference);
        } else if let Some(bound) = (0..bound_columns).find(|&bound| binder.column_matches(slot, bound)) {
            if mode == KeyExpressionMode::Key {
                return Err(DuplicateColumn(slot));
            }
            binder.reuse_column(slot, bound).map_err(Engine)?;
        } else {
            if !binder.lookup_column(slot) {
                return Err(MissingColumn(slot));
            }
            binder.write_column(slot).map_err(Engine)?;
            bound_columns += 1;
        }
    }
    if mode != KeyExpressionMode::Other {
        binder.validate().map_err(Engine)?;
    }
    binder.formalize().map_err(Engine)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyWrapper {
    Hash,
    Key,
    Other,
}

pub(crate) struct KeyShape {
    pub wrapper: KeyWrapper,
    pub arguments: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyTarget {
    Root,
    Argument(usize),
}

pub(crate) enum KeyColumn {
    Missing,
    Expression,
    Column { ty: ColumnType, logical_string: bool },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyValidationStage {
    Create,
    Rebound,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum KeyValidationError<E> {
    Engine(E),
    InvalidShape,
    UnsupportedExpression,
    UnsupportedColumn(KeyTarget),
}

pub(crate) trait KeyValidation {
    type Error;

    fn shape(&self) -> KeyShape;
    fn column(&self, target: KeyTarget) -> KeyColumn;
    fn check_functions(&mut self, target: KeyTarget) -> Result<(), Self::Error>;
    fn formalize(&mut self, target: KeyTarget) -> Result<(), Self::Error>;
    fn check_operands(&mut self, target: KeyTarget) -> Result<(), Self::Error>;
}

fn validate_key_column<V: KeyValidation>(
    validator: &V,
    family: Family,
    target: KeyTarget,
) -> Result<(), KeyValidationError<V::Error>> {
    match validator.column(target) {
        KeyColumn::Missing => Err(KeyValidationError::InvalidShape),
        KeyColumn::Expression if matches!(family, Family::RangeColumns | Family::ListColumns) => {
            Err(KeyValidationError::UnsupportedExpression)
        }
        KeyColumn::Column { ty, logical_string } if !ty.allowed_as_key(family, logical_string) => {
            Err(KeyValidationError::UnsupportedColumn(target))
        }
        _ => Ok(()),
    }
}

pub(crate) fn validate_key<V: KeyValidation>(
    validator: &mut V,
    family: Family,
    stage: KeyValidationStage,
) -> Result<(), KeyValidationError<V::Error>> {
    use KeyTarget::{Argument, Root};
    use KeyValidationError::{Engine, InvalidShape};
    use KeyValidationStage::{Create, Rebound};

    if stage == Rebound {
        validator.formalize(Root).map_err(Engine)?;
    }
    let shape = validator.shape();
    let target = match (stage, family) {
        (Create, Family::Hash) if shape.wrapper == KeyWrapper::Hash && shape.arguments == 1 => Argument(0),
        (Create, Family::Key) if shape.wrapper != KeyWrapper::Key => return Err(InvalidShape),
        (Create, Family::Hash | Family::Other) => return Err(InvalidShape),
        _ => Root,
    };
    if family == Family::Key && shape.arguments < 1 {
        return Err(InvalidShape);
    }

    let check_arguments = family == Family::Key
        || (stage == Rebound
            && matches!(family, Family::RangeColumns | Family::ListColumns)
            && shape.arguments != 0);
    if check_arguments {
        for slot in 0..shape.arguments {
            validate_key_column(validator, family, Argument(slot as usize))?;
        }
    } else {
        validate_key_column(validator, family, target)?;
    }
    if family != Family::Key {
        if stage == Create {
            validator.check_functions(target).map_err(Engine)?;
            validator.formalize(target).map_err(Engine)?;
        }
        validator.check_operands(target).map_err(Engine)?;
    }
    Ok(())
}

pub enum Column<Dependencies> {
    PrimaryKey,
    Ordinary,
    Generated(Dependencies),
}

#[derive(Debug, PartialEq, Eq)]
pub enum CoverageError<E> {
    Read(E),
    MissingPrimaryKeyColumn,
}

pub fn validate_primary_key_coverage<E, Dependencies: IntoIterator<Item = u64>>(
    partitioned: bool,
    has_primary_key: bool,
    partition_keys: usize,
    subpartition_keys: usize,
    mut read_key: impl FnMut(Level, usize) -> Result<Column<Dependencies>, E>,
    mut primary_key_contains: impl FnMut(u64) -> Result<bool, E>,
) -> Result<(), CoverageError<E>> {
    if !partitioned || !has_primary_key {
        return Ok(());
    }
    for (level, count) in [
        (Level::Partition, partition_keys),
        (Level::Subpartition, subpartition_keys),
    ] {
        for slot in 0..count {
            match read_key(level, slot).map_err(CoverageError::Read)? {
                Column::PrimaryKey => (),
                Column::Ordinary => return Err(CoverageError::MissingPrimaryKeyColumn),
                Column::Generated(dependencies) => {
                    let mut dependencies = dependencies.into_iter().peekable();
                    if dependencies.peek().is_none() {
                        // A constant generated key completes this level's coverage check.
                        break;
                    }
                    for dependency in dependencies {
                        if !primary_key_contains(dependency).map_err(CoverageError::Read)? {
                            return Err(CoverageError::MissingPrimaryKeyColumn);
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

pub(crate) struct HeapIndexCoverage {
    pub index_schema: bool,
    pub table_partitioned: bool,
    pub table_with_primary_key: bool,
    pub table_without_primary_key: bool,
    pub local_storage: bool,
    pub partition_keys_valid: bool,
    pub partition_key_count: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HeapIndexCoverageError<E> {
    InvalidArgument,
    Read(E),
    MissingColumn,
}

pub(crate) fn validate_heap_index_coverage<E>(
    facts: HeapIndexCoverage,
    mut index_contains_partition_column: impl FnMut(usize) -> Result<bool, E>,
) -> Result<(), HeapIndexCoverageError<E>> {
    use HeapIndexCoverageError::*;

    if !facts.index_schema {
        return Err(InvalidArgument);
    }
    if !facts.table_partitioned
        || facts.table_with_primary_key
        || (facts.table_without_primary_key && facts.local_storage)
    {
        return Ok(());
    }
    if !facts.partition_keys_valid {
        return Err(InvalidArgument);
    }
    for slot in 0..facts.partition_key_count {
        if !index_contains_partition_column(slot).map_err(Read)? {
            return Err(MissingColumn);
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum IndexPartitionDiagnostic {
    LocalIndex,
    NonGlobalSchema,
    Subpartitions,
    InvalidStorage,
    RangePrefix,
    RangeGenerated,
    MissingIndexColumn,
}

pub(crate) fn validate_index_partition_scope(
    global: bool,
    global_schema: bool,
) -> Result<(), IndexPartitionDiagnostic> {
    if !global {
        Err(IndexPartitionDiagnostic::LocalIndex)
    } else if !global_schema {
        Err(IndexPartitionDiagnostic::NonGlobalSchema)
    } else {
        Ok(())
    }
}

pub(crate) struct IndexPartitionFacts {
    pub has_subpartitions: bool,
    pub supported_storage: bool,
    pub partitioned: bool,
    pub partition_keys: usize,
    pub subpartition_keys: usize,
    pub range_partition: bool,
    pub range_subpartition: bool,
}

pub(crate) struct IndexPartitionColumn {
    pub id: u64,
    pub position: i64,
    pub generated: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum IndexPartitionError<E> {
    Read(E),
    Diagnostic(IndexPartitionDiagnostic),
}

pub(crate) fn validate_index_partition_coverage<E>(
    facts: IndexPartitionFacts,
    mut read_key: impl FnMut(Level, usize) -> Result<IndexPartitionColumn, E>,
    mut has_generated_dependency: impl FnMut(u64) -> Result<bool, E>,
) -> Result<(), IndexPartitionError<E>> {
    use IndexPartitionDiagnostic::*;
    use IndexPartitionError::{Diagnostic, Read};

    if facts.has_subpartitions {
        return Err(Diagnostic(Subpartitions));
    }
    if !facts.supported_storage {
        return Err(Diagnostic(InvalidStorage));
    }
    if !facts.partitioned {
        return Ok(());
    }
    for (level, count, range) in [
        (Level::Partition, facts.partition_keys, facts.range_partition),
        (Level::Subpartition, facts.subpartition_keys, facts.range_subpartition),
    ] {
        for slot in 0..count {
            let column = read_key(level, slot).map_err(Read)?;
            if column.position > 0 {
                if range && column.position as usize != slot + 1 {
                    return Err(Diagnostic(RangePrefix));
                }
            } else if !column.generated {
                return Err(Diagnostic(MissingIndexColumn));
            } else if range {
                return Err(Diagnostic(RangeGenerated));
            } else if has_generated_dependency(column.id).map_err(Read)? {
                // A nonconstant generated partition key must itself be indexed.
                return Err(Diagnostic(MissingIndexColumn));
            }
        }
    }
    Ok(())
}

pub(crate) trait CreationPartitionChecks {
    type Error;

    fn primary_partition_key_count(&self) -> usize;
    fn generated_key(&self, slot: usize) -> Result<Option<u64>, Self::Error>;
    fn rebind_generated_key(&mut self, column_id: u64) -> Result<(), Self::Error>;
    fn check_primary_key_coverage(&mut self) -> Result<(), Self::Error>;
}

pub(crate) fn validate_creation_partition_keys<C: CreationPartitionChecks>(
    checks: &mut C,
) -> Result<(), C::Error> {
    for slot in 0..checks.primary_partition_key_count() {
        if let Some(column_id) = checks.generated_key(slot)? {
            checks.rebind_generated_key(column_id)?;
        }
    }
    checks.check_primary_key_coverage()
}

pub struct ImplicitKeyColumn {
    pub original_rowkey: bool,
    pub hidden: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ImplicitKeyError {
    MissingSchemaColumn,
    NoPrimaryKey,
}

pub fn bind_implicit_key(
    columns: impl IntoIterator<Item = Option<ImplicitKeyColumn>>,
    require_primary_key: bool,
) -> Result<Vec<usize>, ImplicitKeyError> {
    let mut slots = Vec::new();
    // KEY() follows schema column order, which can differ from the PRIMARY KEY clause.
    for (slot, column) in columns.into_iter().enumerate() {
        let column = column.ok_or(ImplicitKeyError::MissingSchemaColumn)?;
        if column.original_rowkey && !column.hidden {
            slots.push(slot);
        }
    }
    if slots.is_empty() && require_primary_key {
        Err(ImplicitKeyError::NoPrimaryKey)
    } else {
        Ok(slots)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ExpressionListError<E> {
    Bind(E),
    EmptyList,
    TooManyFields,
    NestedRow,
    GeneratedWithUdf,
    Duplicate(usize),
}

pub(crate) trait ExpressionBinder {
    type Error;

    fn resolve(&mut self, node: &sql_parser::Node) -> Result<bool, Self::Error>;
    fn retain(&mut self) -> Result<(), Self::Error>;
    fn key_count(&self) -> usize;
    fn keys_equal(&self, left: usize, right: usize) -> bool;
}

pub(crate) fn bind_expression_list<B: ExpressionBinder>(
    binder: &mut B, node: &sql_parser::Node, field_limit: usize, check_duplicates: bool,
) -> Result<(), ExpressionListError<B::Error>> {
    use sql_parser::NodeKind;
    use ExpressionListError::*;

    let explicit_list = node.kind() == NodeKind::ExprList;
    let expressions = if explicit_list {
        let elements = node.partition_value().row.filter(|elements| !elements.is_empty()).ok_or(EmptyList)?;
        if elements.len() > field_limit {
            return Err(TooManyFields);
        }
        elements
    } else {
        std::slice::from_ref(node)
    };
    for expression in expressions {
        if explicit_list && expression.partition_value().expression.kind() == NodeKind::ExprList {
            return Err(NestedRow);
        }
        if binder.resolve(expression).map_err(Bind)? {
            return Err(GeneratedWithUdf);
        }
        binder.retain().map_err(Bind)?;
    }
    let keys = binder.key_count();
    if !explicit_list && keys > field_limit {
        return Err(TooManyFields);
    }
    if check_duplicates {
        for key in 0..keys {
            if (0..key).any(|earlier| binder.keys_equal(key, earlier)) {
                return Err(Duplicate(key));
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FunctionType {
    Hash,
    Key,
    ImplicitKey,
    Range,
    RangeColumns,
    List,
    ListColumns,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FunctionBindingError<E> {
    Binding(E),
    InvalidFamily,
    MissingContext,
}

pub(crate) trait FunctionBinder {
    type Error;

    fn store_expression(&mut self, lowercase: bool) -> Result<(), Self::Error>;
    fn bind_keys(&mut self, kind: FunctionType) -> Result<(), Self::Error>;
    fn apply_keys(&mut self) -> Result<(), Self::Error>;
}

pub(crate) fn bind_function<B: FunctionBinder>(
    binder: &mut B,
    family: crate::partition_values::Family,
    implicit_key: bool,
    has_hash_context: bool,
) -> Result<FunctionType, FunctionBindingError<B::Error>> {
    use crate::partition_values::Family;
    use FunctionBindingError::{Binding, InvalidFamily, MissingContext};

    let kind = match family {
        Family::Hash => FunctionType::Hash,
        Family::Key if implicit_key => FunctionType::ImplicitKey,
        Family::Key => FunctionType::Key,
        Family::Range => FunctionType::Range,
        Family::RangeColumns => FunctionType::RangeColumns,
        Family::List => FunctionType::List,
        Family::ListColumns => FunctionType::ListColumns,
        Family::Other => return Err(InvalidFamily),
    };
    let hash_like = matches!(kind, FunctionType::Hash | FunctionType::Key | FunctionType::ImplicitKey);
    if hash_like && !has_hash_context {
        return Err(MissingContext);
    }
    if !hash_like {
        binder.store_expression(false).map_err(Binding)?;
    }
    binder.bind_keys(kind).map_err(Binding)?;
    binder.apply_keys().map_err(Binding)?;
    if hash_like {
        binder.store_expression(true).map_err(Binding)?;
    }
    Ok(kind)
}

#[derive(Clone, Copy)]
pub(crate) enum StoredFunctionKind {
    Hash,
    ExplicitKey,
    Other,
}

pub(crate) fn stored_function_source(
    text: &[u8],
    kind: StoredFunctionKind,
    inner_table: bool,
) -> Result<Vec<u8>, std::collections::TryReserveError> {
    // The catalog text was formatted with a bounded C string.
    let text = text.split(|&byte| byte == 0).next().unwrap_or_default();
    let (prefix, suffix): (&[u8], &[u8]) = if inner_table {
        (b"partition_", b"")
    } else {
        match kind {
            StoredFunctionKind::Hash => (b"partition_hash(", b")"),
            StoredFunctionKind::ExplicitKey => (b"partition_key(", b")"),
            StoredFunctionKind::Other => (b"(", b")"),
        }
    };
    let mut source = Vec::new();
    source.try_reserve_exact(text.len().saturating_add(prefix.len() + suffix.len()))?;
    source.extend_from_slice(prefix);
    source.extend_from_slice(text);
    source.extend_from_slice(suffix);
    Ok(source)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heap_index_coverage_preserves_validation_and_read_order() {
        use HeapIndexCoverageError::*;

        let global = || HeapIndexCoverage {
            index_schema: true,
            table_partitioned: true,
            table_with_primary_key: false,
            table_without_primary_key: true,
            local_storage: false,
            partition_keys_valid: true,
            partition_key_count: 3,
        };
        let no_read = |_| -> Result<bool, ()> { panic!("unexpected partition key read") };
        let local = HeapIndexCoverage { local_storage: true, partition_keys_valid: false, ..global() };
        assert_eq!(validate_heap_index_coverage(local, no_read), Ok(()));
        let non_index = HeapIndexCoverage { index_schema: false, table_partitioned: false, ..global() };
        assert_eq!(validate_heap_index_coverage(non_index, no_read), Err(InvalidArgument));

        let mut reads = Vec::new();
        let result = validate_heap_index_coverage(global(), |slot| {
            reads.push(slot);
            match slot {
                0 => Ok(true),
                1 => Ok(false),
                _ => Err("not reached"),
            }
        });
        assert_eq!(result, Err(MissingColumn));
        assert_eq!(reads, [0, 1]);
        assert_eq!(
            validate_heap_index_coverage(global(), |_| Err("read failed")),
            Err(Read("read failed")),
        );
    }

    #[test]
    fn alter_admission_loads_every_index_before_checking_keys() {
        #[derive(Default)]
        struct Catalog {
            missing_index: bool,
            current: usize,
            retained: Vec<usize>,
            history: Vec<&'static str>,
        }

        impl AlterKeyCatalog for Catalog {
            type Error = &'static str;

            fn same_type(&self) -> Result<bool, Self::Error> {
                Ok(false)
            }

            fn index_count(&mut self) -> Result<usize, Self::Error> {
                Ok(2)
            }

            fn read_table(&mut self, table: AlterKeyTable) -> Result<bool, Self::Error> {
                match table {
                    AlterKeyTable::Primary => {
                        self.current = 0;
                        Ok(true)
                    }
                    AlterKeyTable::Index(0) => {
                        self.current = 1;
                        Ok(true)
                    }
                    AlterKeyTable::Index(_) => {
                        self.history.push("load last index");
                        if self.missing_index { Err("missing index") } else { Ok(false) }
                    }
                }
            }

            fn retain_table(&mut self) -> Result<(), Self::Error> {
                self.retained.push(self.current);
                Ok(())
            }

            fn find_column(&mut self, slot: usize) -> bool {
                self.current = self.retained[slot];
                true
            }

            fn is_key(&self, level: Level) -> Result<bool, Self::Error> {
                assert!(matches!(level, Level::Partition));
                Ok(true)
            }

            fn global_index(&self) -> bool {
                self.current != 0
            }

            fn validate(&mut self, level: Level) -> Result<(), Self::Error> {
                assert!(matches!(level, Level::Partition));
                self.history.push("validate primary");
                Ok(())
            }
        }

        let mut catalog = Catalog { missing_index: true, ..Catalog::default() };
        assert_eq!(validate_altered_partition_keys(&mut catalog), Err(AlterKeyError::Catalog("missing index")));
        assert_eq!(catalog.history, ["load last index"]);
        let mut catalog = Catalog::default();
        assert_eq!(validate_altered_partition_keys(&mut catalog), Err(AlterKeyError::GlobalIndexTypeChange));
        assert_eq!(catalog.history, ["load last index", "validate primary"]);
    }

    #[test]
    fn validates_the_hash_argument_on_create_and_the_formalized_root_on_rebind() {
        use KeyTarget::{Argument, Root};

        #[derive(Default)]
        struct Validator(Vec<(&'static str, KeyTarget)>);

        impl KeyValidation for Validator {
            type Error = ();

            fn shape(&self) -> KeyShape {
                KeyShape { wrapper: KeyWrapper::Hash, arguments: 1 }
            }

            fn column(&self, target: KeyTarget) -> KeyColumn {
                match target {
                    Argument(0) => KeyColumn::Column { ty: ColumnType::Signed, logical_string: false },
                    Root => KeyColumn::Expression,
                    _ => KeyColumn::Missing,
                }
            }

            fn check_functions(&mut self, target: KeyTarget) -> Result<(), ()> {
                self.0.push(("functions", target));
                Ok(())
            }

            fn formalize(&mut self, target: KeyTarget) -> Result<(), ()> {
                self.0.push(("formalize", target));
                Ok(())
            }

            fn check_operands(&mut self, target: KeyTarget) -> Result<(), ()> {
                self.0.push(("operands", target));
                Ok(())
            }
        }

        let mut validator = Validator::default();
        assert_eq!(validate_key(&mut validator, Family::Hash, KeyValidationStage::Create), Ok(()));
        assert_eq!(validator.0, [
            ("functions", Argument(0)),
            ("formalize", Argument(0)),
            ("operands", Argument(0)),
        ]);
        validator.0.clear();
        assert_eq!(validate_key(&mut validator, Family::Hash, KeyValidationStage::Rebound), Ok(()));
        assert_eq!(validator.0, [("formalize", Root), ("operands", Root)]);
    }

    #[test]
    fn repeated_expression_columns_are_reused_and_explicit_key_columns_are_rejected() {
        #[derive(Default)]
        struct Binder {
            columns: Vec<usize>,
            reused: Vec<(usize, usize)>,
            finished: bool,
        }

        impl KeyExpressionBinding for Binder {
            type Error = ();

            fn reference(&self, _: usize) -> KeyReferenceFacts {
                KeyReferenceFacts {
                    system_function: false,
                    pl_reference: false,
                    qualified: false,
                    column_reference: true,
                }
            }

            fn replace_system_function(&mut self, _: usize) -> Result<(), ()> {
                unreachable!("fixture has only column references")
            }

            fn column_matches(&self, reference: usize, bound: usize) -> bool {
                [b"a", b"b", b"A"][reference].eq_ignore_ascii_case([b"a", b"b", b"A"][self.columns[bound]])
            }

            fn lookup_column(&mut self, _: usize) -> bool {
                true
            }

            fn write_column(&mut self, slot: usize) -> Result<(), ()> {
                self.columns.push(slot);
                Ok(())
            }

            fn reuse_column(&mut self, reference: usize, bound: usize) -> Result<(), ()> {
                self.reused.push((reference, bound));
                Ok(())
            }

            fn validate(&mut self) -> Result<(), ()> {
                Ok(())
            }

            fn formalize(&mut self) -> Result<(), ()> {
                self.finished = true;
                Ok(())
            }
        }

        let facts = ResolvedExpressionFacts {
            references: 3,
            has_subquery: false,
            has_udf: false,
            has_in_list: false,
            has_fulltext: false,
        };
        let mut expression = Binder::default();
        assert_eq!(bind_key_expression(&mut expression, &facts, KeyExpressionMode::Expression), Ok(()));
        assert_eq!(expression.columns, [0, 1]);
        assert_eq!(expression.reused, [(2, 0)]);
        assert!(expression.finished);

        let mut key = Binder::default();
        assert_eq!(
            bind_key_expression(&mut key, &facts, KeyExpressionMode::Key),
            Err(KeyExpressionError::DuplicateColumn(2)),
        );
        assert!(key.reused.is_empty());
        assert!(!key.finished);
    }

    #[test]
    fn stored_partition_source_preserves_syntax_for_catalog_kinds() {
        use StoredFunctionKind::{ExplicitKey, Hash, Other};
        let build = |text, kind, inner| stored_function_source(text, kind, inner).unwrap();
        assert_eq!(build(b"ABS(Ab)", Other, false), b"(ABS(Ab))");
        assert_eq!(build(b"", Other, false), b"()");
        assert_eq!(build(b"ab + 1", Hash, false), b"partition_hash(ab + 1)");
        assert_eq!(build(b"`order`,b", ExplicitKey, false), b"partition_key(`order`,b)");
        assert_eq!(build(b"use_table_key()", Hash, true), b"partition_use_table_key()");
        assert_eq!(build(b"Ab\0ignored", ExplicitKey, false), b"partition_key(Ab)");
    }

    #[test]
    fn partition_function_preserves_expression_storage_order_and_case() {
        use crate::partition_values::Family;

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Step {
            Store(bool),
            Bind(FunctionType),
            Apply,
        }

        #[derive(Default)]
        struct Binder {
            steps: Vec<Step>,
            fail: Option<Step>,
        }

        impl Binder {
            fn step(&mut self, step: Step) -> Result<(), Step> {
                self.steps.push(step);
                if self.fail == Some(step) { Err(step) } else { Ok(()) }
            }
        }

        impl FunctionBinder for Binder {
            type Error = Step;

            fn store_expression(&mut self, lowercase: bool) -> Result<(), Step> {
                self.step(Step::Store(lowercase))
            }

            fn bind_keys(&mut self, kind: FunctionType) -> Result<(), Step> {
                self.step(Step::Bind(kind))
            }

            fn apply_keys(&mut self) -> Result<(), Step> {
                self.step(Step::Apply)
            }
        }

        let mut binder = Binder::default();
        assert_eq!(bind_function(&mut binder, Family::Key, true, false), Err(FunctionBindingError::MissingContext));
        assert!(binder.steps.is_empty());

        assert_eq!(bind_function(&mut binder, Family::Key, true, true), Ok(FunctionType::ImplicitKey));
        assert_eq!(binder.steps, [Step::Bind(FunctionType::ImplicitKey), Step::Apply, Step::Store(true)]);

        let mut binder = Binder { fail: Some(Step::Bind(FunctionType::RangeColumns)), ..Binder::default() };
        assert_eq!(
            bind_function(&mut binder, Family::RangeColumns, false, true),
            Err(FunctionBindingError::Binding(Step::Bind(FunctionType::RangeColumns))),
        );
        assert_eq!(binder.steps, [Step::Store(false), Step::Bind(FunctionType::RangeColumns)]);
    }

    #[test]
    fn expression_list_validates_width_before_binding_and_duplicates_after_binding() {
        use sql_parser::{ParseMode, SqlMode, StackBounds, parse};

        #[derive(Default)]
        struct Binder {
            resolved: usize,
            retained: usize,
            fail_at: Option<usize>,
        }

        impl ExpressionBinder for Binder {
            type Error = usize;

            fn resolve(&mut self, _: &sql_parser::Node) -> Result<bool, usize> {
                self.resolved += 1;
                if self.fail_at == Some(self.resolved) { Err(self.resolved) } else { Ok(false) }
            }

            fn retain(&mut self) -> Result<(), usize> {
                self.retained += 1;
                Ok(())
            }

            fn key_count(&self) -> usize {
                self.retained
            }

            fn keys_equal(&self, left: usize, right: usize) -> bool {
                (left, right) == (1, 0)
            }
        }

        let parsed = parse(
            b"CREATE TABLE t(a INT, b INT) PARTITION BY RANGE COLUMNS(a,A,b) (PARTITION p VALUES LESS THAN(1,2,3))",
            SqlMode::default(), ParseMode::Sql, StackBounds { low: 0, high: usize::MAX },
        ).unwrap_or_else(|_| panic!("invalid test SQL"));
        let node = parsed.root().create_table().unwrap().partition.unwrap().partition().unwrap().expression;

        let mut binder = Binder { fail_at: Some(3), ..Binder::default() };
        assert_eq!(bind_expression_list(&mut binder, node, 2, true), Err(ExpressionListError::TooManyFields));
        assert_eq!(binder.resolved, 0);
        assert_eq!(bind_expression_list(&mut binder, node, 3, true), Err(ExpressionListError::Bind(3)));
        assert_eq!(binder.retained, 2);

        let mut binder = Binder::default();
        assert_eq!(bind_expression_list(&mut binder, node, 3, true), Err(ExpressionListError::Duplicate(1)));
        assert_eq!(binder.retained, 3);
    }

    #[test]
    fn range_index_coverage_requires_partition_order() {
        let facts = IndexPartitionFacts {
            has_subpartitions: false, supported_storage: true, partitioned: true,
            partition_keys: 1, subpartition_keys: 0, range_partition: true, range_subpartition: false,
        };
        let result = validate_index_partition_coverage::<()>(
            facts,
            |_, _| Ok(IndexPartitionColumn { id: 1, position: 2, generated: false }),
            |_| panic!("an indexed partition column does not need dependency lookup"),
        );
        assert_eq!(result, Err(IndexPartitionError::Diagnostic(IndexPartitionDiagnostic::RangePrefix)));
    }

    #[test]
    fn subpartition_diagnostic_precedes_storage_and_key_reads() {
        let facts = IndexPartitionFacts {
            has_subpartitions: true, supported_storage: false, partitioned: true,
            partition_keys: 1, subpartition_keys: 1, range_partition: false, range_subpartition: false,
        };
        let result = validate_index_partition_coverage::<()>(
            facts, |_, _| panic!("subpartitioned indexes are rejected before key reads"),
            |_| unreachable!(),
        );
        assert_eq!(result, Err(IndexPartitionError::Diagnostic(IndexPartitionDiagnostic::Subpartitions)));
    }

    #[test]
    fn generated_hash_key_keeps_dependency_reads_and_coverage_errors_distinct() {
        let check = |dependency| {
            validate_index_partition_coverage(
                IndexPartitionFacts {
                    has_subpartitions: false, supported_storage: true, partitioned: true,
                    partition_keys: 1, subpartition_keys: 0, range_partition: false, range_subpartition: false,
                },
                |_, _| Ok(IndexPartitionColumn { id: 1, position: 0, generated: true }),
                |_| dependency,
            )
        };
        assert_eq!(check(Ok(false)), Ok(()));
        assert_eq!(check(Ok(true)), Err(IndexPartitionError::Diagnostic(IndexPartitionDiagnostic::MissingIndexColumn)));
        assert_eq!(check(Err(-1)), Err(IndexPartitionError::Read(-1)));
    }

    #[test]
    fn final_generated_partition_binding_precedes_coverage() {
        struct Checks {
            rebind: Vec<u64>,
            coverage: bool,
        }

        impl CreationPartitionChecks for Checks {
            type Error = &'static str;

            fn primary_partition_key_count(&self) -> usize {
                3
            }

            fn generated_key(&self, slot: usize) -> Result<Option<u64>, Self::Error> {
                Ok([None, Some(12), Some(14)][slot])
            }

            fn rebind_generated_key(&mut self, column_id: u64) -> Result<(), Self::Error> {
                self.rebind.push(column_id);
                Err("late generated dependency")
            }

            fn check_primary_key_coverage(&mut self) -> Result<(), Self::Error> {
                self.coverage = true;
                Err("missing primary-key dependency")
            }
        }

        let mut checks = Checks {
            rebind: vec![],
            coverage: false,
        };
        assert_eq!(
            validate_creation_partition_keys(&mut checks),
            Err("late generated dependency")
        );
        assert_eq!(checks.rebind, [12]);
        assert!(!checks.coverage);
    }

    #[test]
    fn implicit_key_preserves_schema_order_and_excludes_hidden_columns() {
        let column = |original_rowkey, hidden| {
            Some(ImplicitKeyColumn {
                original_rowkey,
                hidden,
            })
        };
        assert_eq!(
            bind_implicit_key(
                [
                    column(true, true),
                    column(true, false),
                    column(false, false),
                    column(true, false)
                ],
                true,
            ),
            Ok(vec![1, 3])
        );
        assert_eq!(
            bind_implicit_key([column(true, true)], true),
            Err(ImplicitKeyError::NoPrimaryKey)
        );
        assert_eq!(bind_implicit_key([column(true, true)], false), Ok(vec![]));
        assert_eq!(
            bind_implicit_key([None], true),
            Err(ImplicitKeyError::MissingSchemaColumn)
        );
    }

    #[test]
    fn constant_generated_key_finishes_only_its_own_level() {
        let result = validate_primary_key_coverage(
            true,
            true,
            2,
            1,
            |level, slot| match (level, slot) {
                (Level::Partition, 0) => Ok(Column::Generated([])),
                (Level::Partition, _) => Ok(Column::Ordinary),
                (Level::Subpartition, _) => Err("subpartition read"),
            },
            |_| panic!("constant generated keys have no dependencies"),
        );
        assert_eq!(result, Err(CoverageError::Read("subpartition read")));
    }
}
