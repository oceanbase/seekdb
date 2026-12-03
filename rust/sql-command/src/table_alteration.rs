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

use crate::check_constraint::{CheckConstraint, CheckError};
use crate::database_definition::EncodingKind;
use crate::ddl_parallelism::ParallelHint;
use crate::foreign_key::ForeignKeyDeclaration;
use crate::partition_definition::PartitionChange;
use crate::{scalar_table_option, storage_chunk};
use crate::table_copy::TableName;
use sql_parser::{
    AlterColumnDeclarationSyntax, AlterColumnMutationSyntax, AlterConstraintSyntax, AlterIndexSyntax,
    AlterTableOptionSyntax, DatabaseOption, ExpressionInfo, ExpressionRootFunction, Node, NodeKind,
    TableIndexSyntax, TableNameSyntax, expression_root_function,
};

pub(crate) enum AlterDependencyColumn<'a> {
    Other,
    Drop(&'a [u8]),
    Generated(&'a [u8]),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AlterDependencyError<'a, E> {
    Catalog(E),
    InvalidExpression,
    QualifiedColumn,
    MissingColumnName,
    UnknownBuiltin,
    DroppedColumn(&'a [u8]),
}

pub(crate) trait AlterDependencyCatalog {
    type Error;

    fn count(&self) -> Result<usize, Self::Error>;
    fn column(&self, slot: usize) -> Result<AlterDependencyColumn<'_>, Self::Error>;
    fn inspect(&self, source: &[u8]) -> Result<ExpressionInfo, Self::Error>;
    fn builtin_exists(&self, name: &[u8]) -> bool;
}

pub(crate) fn check_altered_generated_dependencies<C: AlterDependencyCatalog>(
    catalog: &C,
) -> Result<(), AlterDependencyError<'_, C::Error>> {
    use AlterDependencyError::*;

    let mut dropped = Vec::new();
    let mut dependencies = Vec::new();
    for slot in 0..catalog.count().map_err(Catalog)? {
        match catalog.column(slot).map_err(Catalog)? {
            AlterDependencyColumn::Other => (),
            AlterDependencyColumn::Drop(name) => dropped.push(name),
            AlterDependencyColumn::Generated(source) => {
                if source.is_empty() {
                    return Err(InvalidExpression);
                }
                let info = catalog.inspect(source).map_err(Catalog)?;
                let root = expression_root_function(&info);
                for column in info.columns {
                    if column.parts.len() > 1 || (column.wildcard && !column.parts.is_empty()) {
                        return Err(QualifiedColumn);
                    }
                    let Some(name) = column.parts.into_iter().next() else {
                        return Err(MissingColumnName);
                    };
                    dependencies.push(name);
                }
                if root == ExpressionRootFunction::Builtin
                    && !catalog.builtin_exists(info.function_name.as_bytes())
                {
                    return Err(UnknownBuiltin);
                }
            }
        }
    }
    if let Some(name) = dropped.into_iter().find(|name| {
        dependencies.iter().any(|dependency| *name == dependency.as_bytes())
    }) {
        return Err(DroppedColumn(name));
    }
    Ok(())
}

pub struct TableAlteration {
    pub name: TableName,
    exchange_partition: bool,
}

#[derive(Clone, Copy)]
pub enum IndexAction {
    Add(AddedIndex),
    Drop,
    Other,
}

#[derive(Clone, Copy)]
pub enum AddedIndex {
    Observed,
    InternalBuild,
}

#[derive(Clone, Copy)]
pub enum ConstraintValidation {
    None,
    Add,
    ChangeState,
}

#[derive(Clone, Copy)]
pub enum ConstraintKind {
    Check,
    NotNull,
    Unknown,
}

pub struct ConstraintFact {
    pub kind: ConstraintKind,
    pub validated: bool,
    pub modify_validation: bool,
    pub column_count: usize,
    pub valid_column: bool,
}

pub struct ForeignKeyFact {
    pub modify_state: bool,
    pub modify_validation: bool,
    pub validated: bool,
}

pub struct PreparedAlteration {
    pub update_global_indexes: bool,
    pub drop_or_truncate_partition: bool,
    pub constraints: ConstraintValidation,
    pub foreign_key: Option<ForeignKeyFact>,
}

pub struct SubmittedAlteration {
    pub tasks: Vec<i64>,
    pub primary_task: i64,
    pub retry: bool,
    pub verify_indexes: bool,
    pub rebuild: bool,
    pub instant_drop_with_lob: bool,
    pub index_results: usize,
}

pub enum AlterationError<E> {
    Service(E),
    InvalidConstraint,
    MissingIndexResult,
}

pub trait AlterTableService {
    type Error;

    fn prepare(&mut self) -> Result<PreparedAlteration, Self::Error>;
    fn constraints(&mut self) -> Vec<ConstraintFact>;
    fn mark_validation_unneeded(&mut self, constraint: usize);
    fn index_actions(&mut self) -> Result<Vec<IndexAction>, Self::Error>;
    fn submit_alteration(&mut self, order: &[usize]) -> Result<SubmittedAlteration, Self::Error>;
    fn exchange_partition(&mut self) -> Result<SubmittedAlteration, Self::Error>;
    fn wait(&mut self, task: i64, retry: bool, cancellable: bool) -> Result<(), Self::Error>;
    fn refresh_schema(&mut self) -> Result<(), Self::Error>;
    fn check_own_index(&mut self, action: usize, result: usize) -> Result<(), Self::Error>;
    fn check_partition_index(&mut self, result: usize) -> Result<(), Self::Error>;
    fn drop_added_index(&mut self, action: usize, result: usize) -> Result<(), Self::Error>;
    fn observe_failed_index(&mut self);
}

impl TableAlteration {
    pub fn execute<S: AlterTableService>(
        &self,
        service: &mut S,
    ) -> Result<(), AlterationError<S::Error>> {
        use AlterationError::Service;

        let request = service.prepare().map_err(Service)?;
        let check = self.prepare_constraints(service, request.constraints)?;
        let foreign_key = request
            .foreign_key
            .as_ref()
            .is_some_and(|key| key.validated && (!key.modify_state || key.modify_validation));
        let response = if self.exchange_partition {
            service.exchange_partition().map_err(Service)?
        } else {
            self.apply_alteration(&request, service)?
        };
        for validate in [
            check,
            foreign_key,
            response.rebuild || response.instant_drop_with_lob,
        ] {
            if validate {
                service.refresh_schema().map_err(Service)?;
                service
                    .wait(response.primary_task, response.retry, true)
                    .map_err(Service)?;
            }
        }
        Ok(())
    }

    fn prepare_constraints<S: AlterTableService>(
        &self,
        service: &mut S,
        validation: ConstraintValidation,
    ) -> Result<bool, AlterationError<S::Error>> {
        if matches!(validation, ConstraintValidation::None) {
            return Ok(false);
        }
        for (index, fact) in service.constraints().into_iter().enumerate() {
            let need_check = if matches!(validation, ConstraintValidation::ChangeState) {
                fact.modify_validation && fact.validated
            } else {
                match fact.kind {
                    ConstraintKind::Check => fact.validated,
                    ConstraintKind::NotNull if fact.column_count == 1 => {
                        fact.valid_column && fact.validated
                    }
                    _ => return Err(AlterationError::InvalidConstraint),
                }
            };
            if need_check {
                return Ok(true);
            }
            service.mark_validation_unneeded(index);
        }
        Ok(false)
    }

    fn apply_alteration<S: AlterTableService>(
        &self,
        request: &PreparedAlteration,
        service: &mut S,
    ) -> Result<SubmittedAlteration, AlterationError<S::Error>> {
        use AlterationError::Service;

        let mut cancellable = true;
        let mut order = Vec::new();
        let mut added = Vec::new();
        for (action, index) in service
            .index_actions()
            .map_err(Service)?
            .into_iter()
            .enumerate()
        {
            match index {
                IndexAction::Add(kind) => added.push((action, kind)),
                IndexAction::Drop => {
                    cancellable = false;
                    order.push(action);
                }
                IndexAction::Other => order.push(action),
            }
        }
        order.extend(added.iter().map(|(action, _)| *action));
        let response = service.submit_alteration(&order).map_err(Service)?;
        if !request.update_global_indexes {
            for task in &response.tasks {
                service
                    .wait(*task, response.retry, cancellable)
                    .map_err(Service)?;
            }
        }
        if request.update_global_indexes && request.drop_or_truncate_partition {
            for result in 0..response.index_results {
                service.check_partition_index(result).map_err(Service)?;
            }
        } else if response.verify_indexes && !response.tasks.is_empty() {
            self.verify_added_indexes(service, &added, response.index_results)?;
        }
        Ok(response)
    }

    fn verify_added_indexes<S: AlterTableService>(
        &self,
        service: &mut S,
        added: &[(usize, AddedIndex)],
        count: usize,
    ) -> Result<(), AlterationError<S::Error>> {
        use AlterationError::{MissingIndexResult, Service};

        for (result, (action, kind)) in added.iter().enumerate() {
            if matches!(kind, AddedIndex::InternalBuild) {
                continue;
            }
            if result >= count {
                return Err(MissingIndexResult);
            }
            if let Err(error) = service.check_own_index(*action, result) {
                for (index, (action, _)) in added.iter().enumerate().take(count) {
                    if index != result && service.drop_added_index(*action, index).is_err() {
                        service.observe_failed_index();
                        break;
                    }
                }
                return Err(Service(error));
            }
        }
        Ok(())
    }
}

pub(crate) enum EncodingApplication {
    Default,
    Conversion,
}

pub enum PrimaryKeyDrop {
    Drop,
    Replacement,
    UnsupportedCompound,
}

pub enum IndexMutation<'a> {
    Drop(&'a [u8]),
    Rename { original: &'a [u8], replacement: &'a [u8] },
    Visibility { name: &'a [u8], visible: bool },
    Parallel { name: &'a [u8], degree: Option<i64> },
    SetPrimary { columns: Vec<&'a [u8]>, replace: bool },
    DropPrimary(PrimaryKeyDrop),
}

impl<'a> IndexMutation<'a> {
    fn bind(syntax: AlterIndexSyntax<'a>, actions: &[Node]) -> Self {
        match syntax {
            AlterIndexSyntax::Drop(name) => Self::Drop(name),
            AlterIndexSyntax::Rename { original, replacement } => Self::Rename { original, replacement },
            AlterIndexSyntax::Visibility { name, visible } => Self::Visibility { name, visible },
            AlterIndexSyntax::Parallel { name, degree } => Self::Parallel {
                name,
                degree: i64::try_from(degree).ok().filter(|&degree| degree > 0),
            },
            AlterIndexSyntax::AddPrimary(columns) => Self::SetPrimary {
                columns: columns.iter().map(Node::as_text).collect(),
                replace: actions.iter().any(|action| action.kind() == NodeKind::PrimaryKeyDrop),
            },
            AlterIndexSyntax::DropPrimary => {
                let mode = match actions {
                    [_] => PrimaryKeyDrop::Drop,
                    [first, second] if matches!(
                        (first.kind(), second.kind()),
                        (NodeKind::PrimaryKey, NodeKind::PrimaryKeyDrop)
                            | (NodeKind::PrimaryKeyDrop, NodeKind::PrimaryKey)
                    ) => PrimaryKeyDrop::Replacement,
                    _ => PrimaryKeyDrop::UnsupportedCompound,
                };
                Self::DropPrimary(mode)
            }
        }
    }
}

pub struct VisibleColumns {
    pub visible: bool,
    pub invisible: bool,
    pub hidden_generated: bool,
}

pub struct ConstraintChanges {
    pub foreign_keys: bool,
    pub checks_added_or_modified: bool,
}

pub enum ConstraintLookup {
    Drop,
    Enforcement,
}

pub struct ConstraintMatches {
    pub check: bool,
    pub foreign_key: bool,
}

pub enum ConstraintNameError {
    AmbiguousDrop,
    AmbiguousEnforcement,
    UnsupportedEnforcement,
    Missing,
    MissingCheck,
}

pub(crate) trait AlterDefinitionCompiler {
    type Error;

    fn target(&mut self, name: TableNameSyntax<'_>) -> Result<TableName, Self::Error>;
    fn begin_actions(&mut self) -> Result<(), Self::Error>;
    fn rename_table(&mut self, name: TableNameSyntax<'_>) -> Result<(), Self::Error>;
    fn begin_table_options(&mut self) -> (scalar_table_option::Context, storage_chunk::Limits);
    fn begin_conversion(&mut self);
    fn default_encoding_is_set(&self, kind: EncodingKind) -> Result<bool, Self::Error>;
    fn lookup_encoding(&self, kind: EncodingKind, name: &[u8]) -> Result<u16, Self::Error>;
    fn apply_encoding(
        &mut self, kind: EncodingKind, id: u16, application: EncodingApplication,
    ) -> Result<(), Self::Error>;
    fn apply_scalar_option(&mut self, option: scalar_table_option::Binding<'_>) -> Result<(), Self::Error>;
    fn apply_json_storage(&mut self, option: storage_chunk::JsonStorage<'_>) -> Result<(), Self::Error>;
    fn register_constraint_action(&mut self);
    fn existing_check_names(&self) -> Vec<Box<[u8]>>;
    fn generate_check_name(&mut self) -> Result<Box<[u8]>, Self::Error>;
    fn add_check(&mut self, check: &CheckConstraint<'_>) -> Result<(), Self::Error>;
    fn add_foreign_key(&mut self, key: &ForeignKeyDeclaration<'_>) -> Result<(), Self::Error>;
    fn drop_foreign_key(&mut self, name: &[u8]) -> Result<(), Self::Error>;
    fn drop_check(&mut self, name: &[u8]) -> Result<bool, Self::Error>;
    fn set_check_enforcement(&mut self, name: &[u8], enforced: bool) -> Result<bool, Self::Error>;
    fn lookup_constraint(
        &self,
        name: &[u8],
        lookup: ConstraintLookup,
    ) -> Result<ConstraintMatches, Self::Error>;
    fn register_index_addition(&mut self);
    fn apply_index_mutation(&mut self, index: IndexMutation<'_>) -> Result<(), Self::Error>;
    fn apply_partition_change(&mut self, change: PartitionChange<'_>) -> Result<(), Self::Error>;
    fn apply_column_declarations(
        &mut self,
        columns: AlterColumnDeclarationSyntax<'_>,
    ) -> Result<(), Self::Error>;
    fn register_column_drop(&mut self) -> Result<(), Self::Error>;
    fn rename_column(&mut self, original: &Node, replacement: &Node) -> Result<(), Self::Error>;
    fn change_column_default(&mut self, column: &Node, value: Option<&Node>) -> Result<(), Self::Error>;
    fn force_columns(&mut self) -> Result<(), Self::Error>;
    fn check_skip_indexes(&mut self) -> Result<(), Self::Error>;
    fn drop_column(&mut self, column: &Node) -> Result<(), Self::Error>;
    fn add_index(&mut self, index: TableIndexSyntax<'_>) -> Result<(), Self::Error>;
    fn column_visibility(&mut self) -> Result<VisibleColumns, Self::Error>;
    fn constraint_changes(&self) -> ConstraintChanges;
    fn check_columns(&mut self) -> Result<(), Self::Error>;
    fn use_inplace_algorithm(&mut self);
    fn finalize_table_options(&mut self) -> Result<bool, Self::Error>;
    fn pin_schema_dependencies(&mut self) -> Result<(), Self::Error>;
    fn apply_parallel_hint(&mut self, hint: ParallelHint) -> Result<(), Self::Error>;
    fn finish_definition(&mut self) -> Result<(), Self::Error>;
}

pub enum AlterBindError<E> {
    Compiler(E),
    Check(CheckError<E>),
    ConstraintName(ConstraintNameError, Box<[u8]>),
    UnknownClause,
    ColumnsAndPartitions,
    InvisibleColumnsOnly,
    ForeignKeyWithOtherActions,
    CheckWithOtherActions,
    RenameToMockParentWithOtherActions,
}

fn bind_table_option_action<'a, C: AlterDefinitionCompiler>(
    action: AlterTableOptionSyntax<'a>,
    compiler: &mut C,
    compressors: impl Iterator<Item = &'a [u8]> + Clone,
) -> Result<(), C::Error> {
    use scalar_table_option::trim_sql_space;

    match action {
        AlterTableOptionSyntax::Rename(name) => compiler.rename_table(name),
        AlterTableOptionSyntax::Options(options) => {
            let (context, limits) = compiler.begin_table_options();
            for option in options {
                let encoding = match option.table_encoding_option() {
                    Some(DatabaseOption::Charset(name)) => Some((EncodingKind::Charset, name)),
                    Some(DatabaseOption::Collation(name)) => Some((EncodingKind::Collation, name)),
                    _ => None,
                };
                if let Some((kind, name)) = encoding {
                    if !compiler.default_encoding_is_set(kind)? {
                        let id = compiler.lookup_encoding(kind, trim_sql_space(name.as_text()))?;
                        compiler.apply_encoding(kind, id, EncodingApplication::Default)?;
                    }
                } else if let Some(storage) = storage_chunk::bind_json_storage(option, limits) {
                    compiler.apply_json_storage(storage)?;
                } else {
                    let bound = scalar_table_option::bind(option, context, compressors.clone());
                    compiler.apply_scalar_option(bound)?;
                }
            }
            Ok(())
        }
        AlterTableOptionSyntax::Convert { charset, collation } => {
            compiler.begin_conversion();
            for (kind, name) in [(EncodingKind::Charset, Some(charset)), (EncodingKind::Collation, collation)] {
                if let Some(name) = name {
                    let id = compiler.lookup_encoding(kind, trim_sql_space(name))?;
                    compiler.apply_encoding(kind, id, EncodingApplication::Conversion)?;
                }
            }
            Ok(())
        }
    }
}

fn bind_constraint_action<C: AlterDefinitionCompiler>(
    syntax: AlterConstraintSyntax<'_>,
    compound: bool,
    compiler: &mut C,
) -> Result<(), AlterBindError<C::Error>> {
    use AlterBindError as Error;
    use AlterConstraintSyntax::*;
    use ConstraintNameError::*;

    compiler.register_constraint_action();
    match syntax {
        AddCheck(_) if compound => Err(Error::CheckWithOtherActions),
        AddCheck(syntax) => {
            let existing = compiler.existing_check_names();
            let check = CheckConstraint::bind(syntax, existing.iter().map(Box::as_ref), || {
                compiler.generate_check_name()
            }).map_err(Error::Check)?;
            compiler.add_check(&check).map_err(Error::Compiler)
        }
        AddForeignKey(syntax) => {
            compiler.add_foreign_key(&ForeignKeyDeclaration::bind(syntax)).map_err(Error::Compiler)
        }
        DropForeignKey(name) => compiler.drop_foreign_key(name).map_err(Error::Compiler),
        DropChecks(names) => {
            for name in names.iter().map(Node::as_text) {
                if !compiler.drop_check(name).map_err(Error::Compiler)? {
                    return Err(Error::ConstraintName(MissingCheck, name.into()));
                }
            }
            Ok(())
        }
        DropNamed(name) => {
            let matches = compiler.lookup_constraint(name, ConstraintLookup::Drop).map_err(Error::Compiler)?;
            match (matches.check, matches.foreign_key) {
                (true, true) => Err(Error::ConstraintName(AmbiguousDrop, name.into())),
                (false, true) => compiler.drop_foreign_key(name).map_err(Error::Compiler),
                (true, false) if compiler.drop_check(name).map_err(Error::Compiler)? => Ok(()),
                _ => Err(Error::ConstraintName(Missing, name.into())),
            }
        }
        SetEnforcement { name, check_only, enforced } => {
            if !check_only {
                let matches = compiler.lookup_constraint(name, ConstraintLookup::Enforcement).map_err(Error::Compiler)?;
                if matches.foreign_key {
                    let error = if matches.check { AmbiguousEnforcement } else { UnsupportedEnforcement };
                    return Err(Error::ConstraintName(error, name.into()));
                }
            }
            if compiler.set_check_enforcement(name, enforced).map_err(Error::Compiler)? {
                Ok(())
            } else {
                let error = if check_only { MissingCheck } else { Missing };
                Err(Error::ConstraintName(error, name.into()))
            }
        }
    }
}

fn bind_actions<'a, C: AlterDefinitionCompiler>(
    actions: &'a [Node],
    compiler: &mut C,
    compressors: impl Iterator<Item = &'a [u8]> + Clone,
) -> Result<bool, AlterBindError<C::Error>> {
    use AlterBindError::*;

    compiler.begin_actions().map_err(Compiler)?;
    let mut deferred_columns = Vec::new();
    let mut deferred_indexes = Vec::new();
    let mut has_add_column = false;
    let mut has_column = false;
    let mut exchange_partition = false;
    for action in actions {
        if let Some(index) = action.index_addition() {
            compiler.register_index_addition();
            deferred_indexes.push(index);
            continue;
        }
        if let Some(index) = action.alter_index() {
            compiler.apply_index_mutation(IndexMutation::bind(index, actions)).map_err(Compiler)?;
            continue;
        }
        if let Some(change) = action.alter_partition_action() {
            if has_column {
                return Err(ColumnsAndPartitions);
            }
            let plan = PartitionChange::bind(change, config::config::max_partition_num());
            exchange_partition |= matches!(plan, PartitionChange::Exchange { .. });
            compiler.apply_partition_change(plan).map_err(Compiler)?;
            continue;
        }
        if let Some(columns) = action.alter_column_declarations() {
            has_column = true;
            has_add_column |= matches!(columns, AlterColumnDeclarationSyntax::Add { .. });
            compiler.apply_column_declarations(columns).map_err(Compiler)?;
            continue;
        }
        if let Some(mutation) = action.alter_column_mutation() {
            use AlterColumnMutationSyntax::*;
            has_column = true;
            match mutation {
                Drop(column) => {
                    compiler.register_column_drop().map_err(Compiler)?;
                    deferred_columns.push(column);
                }
                Rename { original, replacement } => {
                    compiler.rename_column(original, replacement).map_err(Compiler)?;
                }
                Default { column, value } => {
                    compiler.change_column_default(column, value).map_err(Compiler)?;
                }
                Force => compiler.force_columns().map_err(Compiler)?,
            }
            continue;
        }
        if let Some(constraint) = action.alter_constraint() {
            bind_constraint_action(constraint, actions.len() > 1, compiler)?;
            continue;
        }
        let option = action.alter_table_option().ok_or(UnknownClause)?;
        bind_table_option_action(option, compiler, compressors.clone()).map_err(Compiler)?;
    }
    compiler.check_skip_indexes().map_err(Compiler)?;
    for column in &deferred_columns {
        compiler.drop_column(column).map_err(Compiler)?;
    }
    for action in deferred_indexes {
        compiler.add_index(action).map_err(Compiler)?;
    }
    let visibility = compiler.column_visibility().map_err(Compiler)?;
    if !visibility.visible && (visibility.invisible || visibility.hidden_generated) {
        return Err(InvisibleColumnsOnly);
    }
    if actions.len() > 1 {
        let changes = compiler.constraint_changes();
        if changes.foreign_keys {
            return Err(ForeignKeyWithOtherActions);
        }
        if changes.checks_added_or_modified {
            return Err(CheckWithOtherActions);
        }
    }
    compiler.check_columns().map_err(Compiler)?;
    if has_add_column && !deferred_columns.is_empty() {
        compiler.use_inplace_algorithm();
    }
    Ok(exchange_partition)
}

impl TableAlteration {
    pub(crate) fn bind<'a, C: AlterDefinitionCompiler>(
        statement: &'a Node,
        compiler: &mut C,
        compressors: impl Iterator<Item = &'a [u8]> + Clone,
    ) -> Result<Option<Self>, AlterBindError<C::Error>> {
        use AlterBindError::*;

        let Some(syntax) = statement.alter_table() else {
            return Ok(None);
        };
        let name = compiler.target(syntax.name).map_err(Compiler)?;
        let exchange_partition = bind_actions(syntax.actions, compiler, compressors)?;
        let mock_parent = compiler.finalize_table_options().map_err(Compiler)?;
        if mock_parent && syntax.actions.len() > 1 {
            return Err(RenameToMockParentWithOtherActions);
        }
        compiler.pin_schema_dependencies().map_err(Compiler)?;
        compiler.apply_parallel_hint(ParallelHint::bind(syntax.hints)).map_err(Compiler)?;
        compiler.finish_definition().map_err(Compiler)?;
        Ok(Some(Self {
            name,
            exchange_partition,
        }))
    }
}

#[cfg(test)]
mod dependency_tests {
    use super::*;
    use sql_parser::{ColumnReference, ParseDiagnostic, ParseErrorKind};

    struct Catalog {
        bad_builtin: bool,
    }

    impl AlterDependencyCatalog for Catalog {
        type Error = ();

        fn count(&self) -> Result<usize, ()> {
            Ok(4)
        }

        fn column(&self, slot: usize) -> Result<AlterDependencyColumn<'_>, ()> {
            use AlterDependencyColumn::{Drop, Generated};

            Ok(match slot {
                0 => Generated(b"a+b+c"),
                1 => Drop(b"c"),
                2 => Drop(b"b"),
                _ => Generated(b"abs(a)"),
            })
        }

        fn inspect(&self, source: &[u8]) -> Result<ExpressionInfo, ()> {
            let trailing = source == b"abs(a)";
            let columns: &[&str] = if trailing { &["a"] } else { &["a", "b", "c"] };
            Ok(ExpressionInfo {
                root_kind: if trailing { NodeKind::Function } else { NodeKind::Column },
                cast_array: false,
                function_name: if trailing { "abs".into() } else { String::new() },
                qualified_function: false,
                columns: columns.iter().map(|name| ColumnReference {
                    parts: vec![(*name).into()],
                    wildcard: false,
                }).collect(),
                error: String::new(),
                diagnostic: ParseDiagnostic::default(),
                error_kind: ParseErrorKind::Syntax,
            })
        }

        fn builtin_exists(&self, _: &[u8]) -> bool {
            !self.bad_builtin
        }
    }

    #[test]
    fn generated_dependencies_check_all_sources_before_reporting_the_first_drop() {
        assert_eq!(
            check_altered_generated_dependencies(&Catalog { bad_builtin: false }),
            Err(AlterDependencyError::DroppedColumn(b"c")),
        );
        assert_eq!(
            check_altered_generated_dependencies(&Catalog { bad_builtin: true }),
            Err(AlterDependencyError::UnknownBuiltin),
        );
    }
}
