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

use sql_parser::{CheckConstraintSyntax, Node};

pub struct CheckConstraint<'a> {
    pub name: Box<[u8]>,
    pub generated: bool,
    pub enforced: bool,
    pub expression: &'a Node,
}

pub enum CheckError<E> {
    NameService(E),
    EmptyName,
    LongName,
    DuplicateName(Box<[u8]>),
}

impl<'a> CheckConstraint<'a> {
    pub fn bind<'n, E>(
        syntax: CheckConstraintSyntax<'a>,
        names: impl Iterator<Item = &'n [u8]> + Clone,
        mut generate_name: impl FnMut() -> Result<Box<[u8]>, E>,
    ) -> Result<Self, CheckError<E>> {
        let generated = syntax.name.is_none();
        let name = loop {
            let candidate = match syntax.name {
                Some(b"") => return Err(CheckError::EmptyName),
                Some(name) => Box::from(name),
                None => generate_name().map_err(CheckError::NameService)?,
            };
            if candidate.len() > 64 {
                return Err(CheckError::LongName);
            }
            if !names
                .clone()
                .any(|name| name.eq_ignore_ascii_case(&candidate))
            {
                break candidate;
            }
            if !generated {
                return Err(CheckError::DuplicateName(candidate));
            }
        };
        Ok(Self {
            name,
            generated,
            enforced: syntax.enforced,
            expression: syntax.expression,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Enforcement {
    Enforced,
    NotEnforced,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DefinitionFlags {
    pub generated_name: bool,
    pub enforcement: Enforcement,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum InstallError<E> {
    Engine(E),
    MissingExpression,
}

pub(crate) trait DefinitionWriter {
    type Error;

    fn initialize(&mut self, name: &[u8]) -> Result<(), Self::Error>;
    fn bind_expression(&mut self) -> Result<bool, Self::Error>;
    fn publish(&mut self, flags: DefinitionFlags) -> Result<(), Self::Error>;
}

pub(crate) fn install_definition<W: DefinitionWriter>(
    writer: &mut W,
    name: &[u8],
    generated_name: bool,
    enforced: bool,
) -> Result<(), InstallError<W::Error>> {
    writer.initialize(name).map_err(InstallError::Engine)?;
    if !writer.bind_expression().map_err(InstallError::Engine)? {
        return Err(InstallError::MissingExpression);
    }
    let enforcement = if enforced { Enforcement::Enforced } else { Enforcement::NotEnforced };
    writer.publish(DefinitionFlags { generated_name, enforcement }).map_err(InstallError::Engine)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConstraintRollback {
    DropAdded,
    RestoreState {
        enabled: Option<bool>,
        relied: Option<bool>,
        validated: Option<bool>,
    },
}

#[derive(Clone, Copy)]
pub(crate) struct ChangedFlag {
    pub modified: bool,
    pub current: bool,
}

impl ChangedFlag {
    fn previous(self) -> Option<bool> {
        self.modified.then_some(!self.current)
    }
}

pub(crate) fn plan_constraint_rollback(
    added: bool,
    enabled: ChangedFlag,
    relied: ChangedFlag,
    validated: ChangedFlag,
) -> ConstraintRollback {
    if added {
        ConstraintRollback::DropAdded
    } else {
        ConstraintRollback::RestoreState {
            enabled: enabled.previous(),
            relied: relied.previous(),
            validated: validated.previous(),
        }
    }
}

pub(crate) struct ConstraintRollbackState {
    pub enabled: ChangedFlag,
    pub relied: ChangedFlag,
    pub validated: ChangedFlag,
}

pub(crate) trait CheckRollbackService {
    type Error;

    fn prepare(&mut self, added: bool) -> Result<(), Self::Error>;
    fn refresh(&mut self) -> Result<Option<ConstraintRollbackState>, Self::Error>;
    fn drop_added(&mut self) -> Result<(), Self::Error>;
    fn restore_state(
        &mut self, enabled: Option<bool>, relied: Option<bool>, validated: Option<bool>,
    ) -> Result<(), Self::Error>;
    fn before_submit(&mut self);
    fn submit(&mut self) -> Result<(), Self::Error>;
}

pub(crate) fn execute_check_rollback<S: CheckRollbackService>(
    service: &mut S, added: bool, hidden_table: bool,
) -> Result<(), S::Error> {
    let prepared = (|| {
        service.prepare(added)?;
        let Some(state) = service.refresh()? else {
            return Ok(false);
        };
        match plan_constraint_rollback(added, state.enabled, state.relied, state.validated) {
            ConstraintRollback::DropAdded => service.drop_added()?,
            ConstraintRollback::RestoreState { enabled, relied, validated } => {
                service.restore_state(enabled, relied, validated)?;
            }
        }
        Ok(!hidden_table)
    })();
    service.before_submit();
    if prepared? {
        service.submit()?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ValidationOperation {
    Add,
    ChangeState,
    Other,
}

pub(crate) struct PublicationConstraint {
    pub id: u64,
    pub not_null: bool,
    pub validated: bool,
    pub changes_validation: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PublicationError<E> {
    Service(E),
    Named(E),
    InvalidConstraint,
    HiddenTableMissing,
    ConstraintMissing,
}

pub(crate) trait ValidationPublisher {
    type Error;

    fn prepare(&mut self, added_id: Option<u64>) -> Result<usize, Self::Error>;
    fn constraint(&mut self, slot: usize) -> Option<PublicationConstraint>;
    fn prepare_timeout(&mut self) -> Result<(), Self::Error>;
    fn publish_hidden(&mut self) -> Result<bool, Self::Error>;
    fn named_column(&mut self) -> Option<u64>;
    fn mark_column_not_null(&mut self, id: u64) -> Result<(), Self::Error>;
    fn refresh_named(&mut self) -> Result<bool, Self::Error>;
    fn is_column_nullable(&mut self, id: u64) -> Result<bool, Self::Error>;
    fn before_named_publish(&mut self);
    fn publish_named(&mut self) -> Result<(), Self::Error>;
}

pub(crate) fn publish_validation<P: ValidationPublisher>(
    publisher: &mut P, operation: ValidationOperation, target_id: u64, hidden_table: bool,
) -> Result<(), PublicationError<P::Error>> {
    use PublicationError::{ConstraintMissing, HiddenTableMissing, InvalidConstraint, Named, Service};
    use ValidationOperation::{Add, ChangeState};

    let count = publisher.prepare((operation == Add).then_some(target_id)).map_err(Service)?;
    let mut selected = None;
    for slot in 0..count {
        let constraint = publisher.constraint(slot).ok_or(InvalidConstraint)?;
        if count == 1 || constraint.id == target_id {
            selected = Some(constraint);
            break;
        }
    }
    let constraint = selected.ok_or(InvalidConstraint)?;
    publisher.prepare_timeout().map_err(Service)?;
    if !constraint.not_null {
        return Ok(());
    }
    if hidden_table {
        return if publisher.publish_hidden().map_err(Service)? { Ok(()) } else { Err(HiddenTableMissing) };
    }
    if !constraint.validated || (operation != Add && !(operation == ChangeState && constraint.changes_validation)) {
        return Ok(());
    }

    let prepared = (|| {
        let column = publisher.named_column().ok_or(InvalidConstraint)?;
        publisher.mark_column_not_null(column).map_err(Named)?;
        if publisher.refresh_named().map_err(Named)? {
            Ok(true)
        } else if publisher.is_column_nullable(column).map_err(Named)? {
            Err(ConstraintMissing)
        } else {
            Ok(false)
        }
    })();
    publisher.before_named_publish();
    if prepared? {
        publisher.publish_named().map_err(Named)?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ValidationKind {
    EmptyTable,
    Check,
    NotNull,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ValidationError<E> {
    Engine(E),
    MissingPredicate,
    TableNotEmpty,
    CheckViolated,
    InvalidNull,
}

pub(crate) trait ValidationProbe {
    type Error;

    fn prepare(&mut self, predicate: &[u8]) -> Result<(), Self::Error>;
    fn before_query(&mut self);
    fn found_violation(&mut self) -> Result<bool, Self::Error>;
}

pub(crate) fn validation_kind(empty_table: bool, check: bool, alter_state: bool) -> ValidationKind {
    if empty_table {
        ValidationKind::EmptyTable
    } else if check || alter_state {
        ValidationKind::Check
    } else {
        ValidationKind::NotNull
    }
}

pub(crate) fn validate_constraint<P: ValidationProbe>(
    probe: &mut P, kind: ValidationKind, predicate: &[u8],
) -> Result<(), ValidationError<P::Error>> {
    let predicate = if kind == ValidationKind::EmptyTable { b"1 != 1" } else { predicate };
    let prepared = if predicate.is_empty() {
        Err(ValidationError::MissingPredicate)
    } else {
        probe.prepare(predicate).map_err(ValidationError::Engine)
    };
    probe.before_query();
    prepared?;
    if !probe.found_violation().map_err(ValidationError::Engine)? {
        return Ok(());
    }
    Err(match kind {
        ValidationKind::EmptyTable => ValidationError::TableNotEmpty,
        ValidationKind::Check => ValidationError::CheckViolated,
        ValidationKind::NotNull => ValidationError::InvalidNull,
    })
}

pub(crate) struct ExpressionShape {
    pub user_function: bool,
    pub subquery: bool,
    pub aggregate: bool,
    pub pseudo_column: bool,
    pub window_function: bool,
    pub variable: bool,
}

pub(crate) enum ShapeError {
    UserFunction,
    Subquery,
    Aggregate,
    PseudoColumn,
    WindowFunction,
    Variable,
}

impl ExpressionShape {
    pub(crate) fn validate(self) -> Result<(), ShapeError> {
        use ShapeError::*;
        [
            (self.user_function, UserFunction),
            (self.subquery, Subquery),
            (self.aggregate, Aggregate),
            (self.pseudo_column, PseudoColumn),
            (self.window_function, WindowFunction),
            (self.variable, Variable),
        ]
        .into_iter()
        .find_map(|(present, error)| present.then_some(error))
        .map_or(Ok(()), Err)
    }
}

pub(crate) struct Reference {
    pub system_function: bool,
    pub qualified: bool,
    pub matches_declared_column: bool,
}

pub(crate) struct Column {
    pub id: u64,
    pub hidden: bool,
    pub auto_increment: bool,
}

pub(crate) struct ExpressionType {
    pub integer_literal: bool,
    pub boolean_operator: bool,
    pub system_function: bool,
    pub tinyint_result: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ExpressionError<E> {
    Service(E),
    ImpureFunction,
    QualifiedColumn,
    MissingColumn,
    OtherColumn,
    AutoIncrement,
    NonBoolean,
}

pub(crate) trait ExpressionBinder {
    type Error;

    fn reference(&self, slot: usize) -> Reference;
    fn function_is_impure(&mut self, slot: usize) -> Result<bool, Self::Error>;
    fn link_function_argument(&mut self, previous: usize) -> Result<(), Self::Error>;
    fn bind_function(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn select_column(&mut self, slot: usize) -> Option<Column>;
    fn bind_selected_column(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn publish_column_ids(&mut self, ids: &[u64]) -> Result<(), Self::Error>;
    fn formalize(&mut self) -> Result<ExpressionType, Self::Error>;
    fn store_expression(&mut self) -> Result<(), Self::Error>;
    fn publish_references(&mut self) -> Result<(), Self::Error>;
}

pub(crate) fn bind_expression<B: ExpressionBinder>(
    binder: &mut B,
    count: usize,
    column_level: bool,
) -> Result<(), (usize, ExpressionError<B::Error>)> {
    use ExpressionError::*;

    let mut functions = 0;
    let mut columns = Vec::new();
    for slot in 0..count {
        let service = |error| (slot, Service(error));
        let reference = binder.reference(slot);
        if reference.system_function {
            if binder.function_is_impure(slot).map_err(service)? {
                return Err((slot, ImpureFunction));
            }
            for previous in 0..functions {
                binder.link_function_argument(previous).map_err(service)?;
            }
            binder.bind_function(slot).map_err(service)?;
            functions += 1;
        } else {
            if reference.qualified {
                return Err((slot, QualifiedColumn));
            }
            if column_level && !reference.matches_declared_column {
                return Err((slot, OtherColumn));
            }
            let column = binder.select_column(slot)
                .filter(|column| column_level || !column.hidden)
                .ok_or((slot, MissingColumn))?;
            if column.auto_increment {
                return Err((slot, AutoIncrement));
            }
            if !columns.contains(&column.id) {
                columns.push(column.id);
            }
            binder.bind_selected_column(slot).map_err(service)?;
        }
    }

    let service = |error| (count, Service(error));
    binder.publish_column_ids(&columns).map_err(service)?;
    let result = binder.formalize().map_err(service)?;
    if !(result.integer_literal || result.boolean_operator
        || (result.system_function && result.tinyint_result))
    {
        return Err((count, NonBoolean));
    }
    binder.store_expression().map_err(service)?;
    binder.publish_references().map_err(service)
}

#[derive(Clone, Copy)]
pub(crate) enum StoredKind {
    Check,
    NotNull,
    Other,
}

pub(crate) struct StoredConstraint {
    pub kind: StoredKind,
    pub column_count: usize,
    pub original_column_present: bool,
}

pub(crate) fn new_column_checks(
    constraints: impl IntoIterator<Item = Option<StoredConstraint>>,
) -> Result<Vec<usize>, CatalogError<()>> {
    let mut pending = Vec::new();
    for (slot, constraint) in constraints.into_iter().enumerate() {
        let constraint = constraint.ok_or(CatalogError::InvalidReference)?;
        if matches!(constraint.kind, StoredKind::Check)
            && constraint.column_count == 1
            && !constraint.original_column_present
        {
            pending.push(slot);
        }
    }
    Ok(pending)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CatalogError<E> {
    Service(E),
    InvalidReference,
}

pub(crate) trait CatalogRefill {
    type Error;

    fn kind(&self, slot: usize) -> Option<StoredKind>;
    fn read_references(&mut self, slot: usize) -> Result<usize, Self::Error>;
    fn references_new_column(&self) -> bool;
    fn column_id(&self, reference: usize) -> Result<u64, Self::Error>;
    fn store_column_ids(&mut self, slot: usize, ids: &[u64]) -> Result<(), Self::Error>;
    fn refill_not_null(&mut self, slot: usize) -> Result<(), Self::Error>;
}

pub(crate) fn refill_new_column<C: CatalogRefill>(
    catalog: &mut C,
    pending: &[usize],
    column_id: u64,
) -> Result<(), CatalogError<C::Error>> {
    for &slot in pending {
        if catalog.read_references(slot).map_err(CatalogError::Service)? != 1 {
            return Err(CatalogError::InvalidReference);
        }
        if catalog.references_new_column() {
            catalog.store_column_ids(slot, &[column_id]).map_err(CatalogError::Service)?;
        }
    }
    Ok(())
}

pub(crate) fn refill_table<C: CatalogRefill>(
    catalog: &mut C,
    count: usize,
) -> Result<(), CatalogError<C::Error>> {
    for slot in 0..count {
        match catalog.kind(slot).ok_or(CatalogError::InvalidReference)? {
            StoredKind::Check => {
                let count = catalog.read_references(slot).map_err(CatalogError::Service)?;
                let mut ids = Vec::new();
                for reference in 0..count {
                    ids.push(catalog.column_id(reference).map_err(CatalogError::Service)?);
                }
                catalog.store_column_ids(slot, &ids).map_err(CatalogError::Service)?;
            }
            StoredKind::NotNull => catalog.refill_not_null(slot).map_err(CatalogError::Service)?,
            StoredKind::Other => (),
        }
    }
    Ok(())
}

pub(crate) struct RenameReference {
    pub renamed: bool,
    pub qualified: bool,
}

pub(crate) fn bind_renamed_check<E>(
    references: impl IntoIterator<Item = RenameReference>,
    mut bind_column: impl FnMut(usize) -> Result<(), E>,
) -> Result<bool, CatalogError<E>> {
    let mut renamed = false;
    for (slot, reference) in references.into_iter().enumerate() {
        renamed |= reference.renamed;
        if reference.qualified {
            return Err(CatalogError::InvalidReference);
        }
        bind_column(slot).map_err(CatalogError::Service)?;
    }
    Ok(renamed)
}

pub(crate) fn renamed_expression_sql(
    source: &[u8],
    references: impl IntoIterator<Item = (usize, usize)>,
    new_name: &[u8],
) -> Option<Vec<u8>> {
    let mut sql = Vec::new();
    let mut pos = 0;
    for (start, end) in references {
        sql.extend_from_slice(source.get(pos..start)?);
        source.get(start..end)?;
        sql.push(b'`');
        for &byte in new_name {
            if byte == b'`' {
                sql.push(b'`');
            }
            sql.push(byte);
        }
        sql.push(b'`');
        pos = end;
    }
    sql.extend_from_slice(source.get(pos..)?);
    Some(sql)
}

pub(crate) trait RenameChecks {
    type Error;

    fn has_expression(&self, slot: usize) -> bool;
    fn matches_drop(&self, slot: usize, dropped: usize) -> bool;
    fn rebuild(&mut self, slot: usize) -> Result<bool, Self::Error>;
    fn apply_expression(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn persist_expression(&mut self, slot: usize) -> Result<(), Self::Error>;
}

pub(crate) fn rewrite_renamed_checks<C: RenameChecks>(
    catalog: &mut C,
    count: usize,
    drop_count: usize,
    persist: bool,
) -> Result<(), C::Error> {
    for slot in 0..count {
        if !catalog.has_expression(slot) || (0..drop_count).any(|dropped| catalog.matches_drop(slot, dropped)) {
            continue;
        }
        if catalog.rebuild(slot)? {
            catalog.apply_expression(slot)?;
            if persist {
                catalog.persist_expression(slot)?;
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CatalogOperation {
    Add,
    Drop,
    ChangeState,
    Other,
}

pub(crate) struct CatalogConstraint<'a> {
    pub name: &'a [u8],
    pub id: Option<u64>,
    pub primary: bool,
    pub check_columns: &'a [u64],
}

pub(crate) trait AlterCatalog {
    type Error;

    fn pending(&self, slot: usize) -> CatalogConstraint<'_>;
    fn stored(&self, slot: usize) -> CatalogConstraint<'_>;
    fn names_equal(&self, left: &[u8], right: &[u8]) -> bool;
    fn database_name_exists(&mut self, slot: usize) -> Result<bool, Self::Error>;
    fn bind_existing(&mut self, pending: usize, stored: usize);
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AlterCatalogError<E> {
    Service(E),
    Duplicate(usize),
    Missing,
    DropPrimary,
    ChangePrimaryState,
}

pub(crate) fn admit_alter_constraints<C: AlterCatalog>(
    catalog: &mut C,
    operation: CatalogOperation,
    pending_count: usize,
    stored_count: usize,
) -> Result<(), AlterCatalogError<C::Error>> {
    use AlterCatalogError::*;
    for slot in 0..pending_count {
        if operation == CatalogOperation::Add && catalog.database_name_exists(slot).map_err(Service)? {
            return Err(Duplicate(slot));
        }
        let pending = catalog.pending(slot);
        if (slot + 1..pending_count).any(|other| {
            catalog.names_equal(pending.name, catalog.pending(other).name)
        }) {
            return Err(Duplicate(slot));
        }

        let stored_slot = (0..stored_count)
            .find(|&index| catalog.names_equal(pending.name, catalog.stored(index).name));
        match operation {
            CatalogOperation::Add if stored_slot.is_some() => return Err(Duplicate(slot)),
            CatalogOperation::Drop | CatalogOperation::ChangeState => {
                let stored_slot = stored_slot.ok_or(Missing)?;
                let stored = catalog.stored(stored_slot);
                if pending.id.is_some() && pending.id != stored.id {
                    return Err(Missing);
                }
                if stored.primary {
                    return Err(if operation == CatalogOperation::Drop { DropPrimary } else { ChangePrimaryState });
                }
                catalog.bind_existing(slot, stored_slot);
            }
            _ => {}
        }
    }
    Ok(())
}

pub(crate) fn retained_check_for_drop(
    catalog: &impl AlterCatalog,
    columns: impl IntoIterator<Item = u64>,
    pending_count: usize,
    stored_count: usize,
) -> Option<(usize, u64)> {
    for column in columns {
        for slot in 0..stored_count {
            let stored = catalog.stored(slot);
            if stored.check_columns.contains(&column)
                && !(0..pending_count).any(|pending| {
                    catalog.names_equal(stored.name, catalog.pending(pending).name)
                })
            {
                return Some((slot, column));
            }
        }
    }
    None
}

pub(crate) trait CreatedConstraintReader {
    type Error;

    fn name_is_empty(&self, slot: usize) -> bool;
    fn database_name_exists(&mut self, slot: usize) -> Result<bool, Self::Error>;
}

pub(crate) fn admit_created_constraint_names<C: CreatedConstraintReader>(
    catalog: &mut C,
    count: usize,
    temporary: bool,
) -> Result<(), CreatedNameError<C::Error>> {
    for slot in 0..count {
        if catalog.name_is_empty(slot) {
            return Err(CreatedNameError::Missing);
        }
        if !temporary && catalog.database_name_exists(slot).map_err(CreatedNameError::Service)? {
            return Err(CreatedNameError::Duplicate(slot));
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CreatedNameError<E> {
    Service(E),
    Missing,
    Duplicate(usize),
}

pub(crate) trait CopiedConstraintWriter {
    type Error;

    fn generate_name(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn matches_previous(&self, slot: usize) -> bool;
    fn database_name_exists(&mut self) -> Result<bool, Self::Error>;
    fn apply_copy(&mut self, slot: usize) -> Result<(), Self::Error>;
}

pub(crate) fn bind_copied_constraints<W: CopiedConstraintWriter>(
    writer: &mut W,
    count: usize,
    temporary: bool,
) -> Result<(), W::Error> {
    for slot in 0..count {
        loop {
            writer.generate_name(slot)?;
            if writer.matches_previous(slot.saturating_sub(1)) {
                continue;
            }
            if temporary || !writer.database_name_exists()? {
                break;
            }
        }
        writer.apply_copy(slot)?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConstraintNamespace {
    Check,
    ForeignKey,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum MoveNameError<E> {
    Service(E),
    Duplicate(ConstraintNamespace, usize),
}

pub(crate) fn admit_constraint_move<E>(
    same_database: bool,
    temporary: bool,
    checks: usize,
    foreign_keys: usize,
    mut exists: impl FnMut(ConstraintNamespace, usize) -> Result<bool, E>,
) -> Result<(), MoveNameError<E>> {
    use ConstraintNamespace::{Check, ForeignKey};

    if same_database {
        return Ok(());
    }
    let checks = if temporary { 0 } else { checks };
    for (namespace, count) in [(Check, checks), (ForeignKey, foreign_keys)] {
        for slot in 0..count {
            if exists(namespace, slot).map_err(MoveNameError::Service)? {
                return Err(MoveNameError::Duplicate(namespace, slot));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renames_only_checked_columns_and_preserves_literals_and_other_identifiers() {
        use sql_parser::{parse, ParseMode, SqlMode, StackBounds};
        let source = br#"(`Old` > 0 AND abs(OLD) < other) OR other = 'OLD' /* OLD */"#;
        let parsed = parse(source, SqlMode::default(), ParseMode::Expression,
            StackBounds { low: 0, high: usize::MAX }).unwrap();
        let mut names = Vec::new();
        let mut changes = Vec::new();
        parsed.column_occurrences(|name, qualified| {
            let name = name.unwrap();
            assert!(!qualified);
            names.push(name.as_text().to_vec());
            if name.as_text().eq_ignore_ascii_case(b"old") {
                changes.push((name.span().start, name.span().end));
            }
        });
        assert_eq!(names, [b"Old".as_slice(), b"OLD", b"other", b"other"]);
        let renamed = renamed_expression_sql(source, changes, b"c`ol").unwrap();
        assert_eq!(renamed, br#"(`c``ol` > 0 AND abs(`c``ol`) < other) OR other = 'OLD' /* OLD */"#);
    }

    #[test]
    fn renames_partition_expression_lists_using_the_configured_identifier_quotes() {
        use sql_parser::{parse, ParseMode, SqlMode, StackBounds};
        let sql = br#"year("a,b"), coalesce(`part`, 0), "a,b""#;
        let mode = SqlMode { ansi_quotes: true, ..SqlMode::default() };
        let parsed = parse(sql, mode, ParseMode::ExpressionList, StackBounds { low: 0, high: usize::MAX }).unwrap();
        let mut references = Vec::new();
        let mut renamed = Vec::new();
        parsed.column_occurrences(|name, qualified| {
            assert!(!qualified);
            let column = name.unwrap();
            references.push(column.as_text().to_vec());
            if column.as_text() == b"a,b" {
                renamed.push((column.span().start, column.span().end));
            }
        });
        assert_eq!(references, [b"a,b".as_slice(), b"part", b"a,b"]);
        assert_eq!(renamed_expression_sql(sql, renamed, b"new").unwrap(),
            b"year(`new`), coalesce(`part`, 0), `new`");
        assert!(parse(b"year(a),", mode, ParseMode::ExpressionList,
            StackBounds { low: 0, high: usize::MAX }).is_err());
    }

    #[test]
    fn failed_check_rebinding_keeps_constraint_column_ids_intact() {
        struct Refill(Vec<u64>);
        impl CatalogRefill for Refill {
            type Error = ();
            fn kind(&self, _: usize) -> Option<StoredKind> { Some(StoredKind::Check) }
            fn read_references(&mut self, _: usize) -> Result<usize, ()> { Ok(2) }
            fn references_new_column(&self) -> bool { false }
            fn column_id(&self, slot: usize) -> Result<u64, ()> { [18].get(slot).copied().ok_or(()) }
            fn store_column_ids(&mut self, _: usize, ids: &[u64]) -> Result<(), ()> {
                self.0 = ids.to_vec();
                Ok(())
            }
            fn refill_not_null(&mut self, _: usize) -> Result<(), ()> { Ok(()) }
        }
        let mut writer = Refill(vec![11, 19]);
        assert!(refill_table(&mut writer, 1).is_err());
        assert_eq!(writer.0, [11, 19]);
    }

    #[test]
    fn cross_database_move_checks_check_names_before_foreign_keys() {
        use ConstraintNamespace::{Check, ForeignKey};
        let mut reads = Vec::new();
        let mut exists = |namespace, slot| {
            reads.push((namespace, slot));
            Ok::<_, ()>(slot == 1)
        };
        assert_eq!(admit_constraint_move(true, false, 2, 2, &mut exists), Ok(()));
        assert_eq!(
            admit_constraint_move(false, false, 2, 2, &mut exists),
            Err(MoveNameError::Duplicate(Check, 1))
        );
        assert_eq!(
            admit_constraint_move(false, true, 2, 2, &mut exists),
            Err(MoveNameError::Duplicate(ForeignKey, 1))
        );
        assert_eq!(reads, [(Check, 0), (Check, 1), (ForeignKey, 0), (ForeignKey, 1)]);
    }

    struct CreateNames<'a> {
        names: &'a [&'a [u8]],
        reads: Vec<usize>,
    }

    impl CreatedConstraintReader for CreateNames<'_> {
        type Error = ();

        fn name_is_empty(&self, slot: usize) -> bool {
            self.names[slot].is_empty()
        }

        fn database_name_exists(&mut self, slot: usize) -> Result<bool, ()> {
            self.reads.push(slot);
            Ok(self.names[slot] == b"taken")
        }
    }

    #[test]
    fn created_constraint_checks_name_before_database_and_stops_on_conflict() {
        let mut catalog = CreateNames { names: &[b"taken", b""], reads: vec![] };
        assert_eq!(
            admit_created_constraint_names(&mut catalog, 2, false),
            Err(CreatedNameError::Duplicate(0))
        );
        assert_eq!(catalog.reads, [0]);
        catalog.reads.clear();
        assert_eq!(admit_created_constraint_names(&mut catalog, 2, true), Err(CreatedNameError::Missing));
        assert!(catalog.reads.is_empty());
    }

    struct CopyNames {
        names: [&'static str; 2],
        candidate: &'static str,
        generated: std::collections::VecDeque<&'static str>,
        looked_up: Vec<&'static str>,
    }

    impl CopiedConstraintWriter for CopyNames {
        type Error = ();

        fn generate_name(&mut self, _: usize) -> Result<(), ()> {
            self.candidate = self.generated.pop_front().ok_or(())?;
            Ok(())
        }

        fn matches_previous(&self, slot: usize) -> bool {
            self.candidate == self.names[slot]
        }

        fn database_name_exists(&mut self) -> Result<bool, ()> {
            self.looked_up.push(self.candidate);
            Ok(self.candidate == "taken")
        }

        fn apply_copy(&mut self, slot: usize) -> Result<(), ()> {
            self.names[slot] = self.candidate;
            Ok(())
        }
    }

    #[test]
    fn copied_constraints_retry_previous_name_and_database_collisions_in_order() {
        let mut catalog = CopyNames {
            names: ["source_first", "source_second"],
            candidate: "",
            generated: ["source_first", "taken", "first", "first", "second"].into(),
            looked_up: vec![],
        };
        assert_eq!(bind_copied_constraints(&mut catalog, 2, false), Ok(()));
        assert_eq!(catalog.names, ["first", "second"]);
        assert_eq!(catalog.looked_up, ["taken", "first", "second"]);
    }

    struct AlterFixture {
        pending: Vec<(&'static [u8], Option<u64>)>,
        stored: Vec<(&'static [u8], u64, bool, &'static [u64])>,
        database: Result<bool, i32>,
        bindings: Vec<(usize, usize)>,
    }

    impl AlterCatalog for AlterFixture {
        type Error = i32;

        fn pending(&self, slot: usize) -> CatalogConstraint<'_> {
            let (name, id) = self.pending[slot];
            CatalogConstraint { name, id, primary: false, check_columns: &[] }
        }

        fn stored(&self, slot: usize) -> CatalogConstraint<'_> {
            let (name, id, primary, check_columns) = self.stored[slot];
            CatalogConstraint { name, id: Some(id), primary, check_columns }
        }

        fn names_equal(&self, left: &[u8], right: &[u8]) -> bool {
            left.eq_ignore_ascii_case(right)
        }

        fn database_name_exists(&mut self, _: usize) -> Result<bool, i32> {
            self.database
        }

        fn bind_existing(&mut self, pending: usize, stored: usize) {
            self.bindings.push((pending, stored));
        }
    }

    #[test]
    fn alter_constraint_admission_preserves_errors_and_catalog_identity() {
        let mut catalog = AlterFixture {
            pending: vec![(b"CHECK_A", Some(8)), (b"primary", Some(7))],
            stored: vec![(b"check_a", 8, false, &[40]), (b"PRIMARY", 7, true, &[])],
            database: Err(-8),
            bindings: vec![],
        };
        assert_eq!(
            admit_alter_constraints(&mut catalog, CatalogOperation::Add, 2, 2),
            Err(AlterCatalogError::Service(-8))
        );
        assert_eq!(
            admit_alter_constraints(&mut catalog, CatalogOperation::Drop, 2, 2),
            Err(AlterCatalogError::DropPrimary)
        );
        assert_eq!(catalog.bindings, [(0, 0)]);
        catalog.pending[0].1 = Some(7);
        assert_eq!(
            admit_alter_constraints(&mut catalog, CatalogOperation::ChangeState, 2, 2),
            Err(AlterCatalogError::Missing)
        );
    }

    #[test]
    fn dropping_columns_reports_the_first_retained_check_in_catalog_order() {
        let catalog = AlterFixture {
            pending: vec![(b"FIRST", Some(1))],
            stored: vec![
                (b"first", 1, false, &[40]),
                (b"second", 2, false, &[40, 41]),
                (b"third", 3, false, &[40]),
            ],
            database: Ok(false),
            bindings: vec![],
        };
        assert_eq!(retained_check_for_drop(&catalog, [99, 40, 41], 1, 3), Some((1, 40)));
        assert_eq!(retained_check_for_drop(&catalog, [99], 1, 3), None);
    }

    use sql_parser::{parse, ParseMode, SqlMode, StackBounds};

    #[test]
    fn rename_skips_dropped_checks_and_stops_before_persisting_a_failed_update() {
        #[derive(Default)]
        struct Catalog(Vec<(&'static str, usize)>);

        impl RenameChecks for Catalog {
            type Error = ();

            fn has_expression(&self, slot: usize) -> bool {
                slot != 0
            }

            fn matches_drop(&self, slot: usize, dropped: usize) -> bool {
                assert_ne!(slot, 0);
                slot == 1 && dropped == 1
            }

            fn rebuild(&mut self, slot: usize) -> Result<bool, ()> {
                self.0.push(("rebuild", slot));
                Ok(slot != 2)
            }

            fn apply_expression(&mut self, slot: usize) -> Result<(), ()> {
                self.0.push(("apply", slot));
                if slot == 4 { Err(()) } else { Ok(()) }
            }

            fn persist_expression(&mut self, slot: usize) -> Result<(), ()> {
                self.0.push(("persist", slot));
                Ok(())
            }
        }

        let mut catalog = Catalog::default();
        assert_eq!(rewrite_renamed_checks(&mut catalog, 6, 2, true), Err(()));
        assert_eq!(
            catalog.0,
            [("rebuild", 2), ("rebuild", 3), ("apply", 3), ("persist", 3),
             ("rebuild", 4), ("apply", 4)],
        );

        let mut catalog = Catalog::default();
        assert_eq!(rewrite_renamed_checks(&mut catalog, 4, 2, false), Ok(()));
        assert_eq!(catalog.0, [("rebuild", 2), ("rebuild", 3), ("apply", 3)]);
    }

    #[test]
    fn new_column_refill_preflights_every_constraint() {
        let pending = || Some(StoredConstraint {
            kind: StoredKind::Check,
            column_count: 1,
            original_column_present: false,
        });
        let unrelated = Some(StoredConstraint {
            kind: StoredKind::NotNull,
            column_count: 1,
            original_column_present: false,
        });
        assert_eq!(new_column_checks([pending(), unrelated, pending()]), Ok(vec![0, 2]));
        assert_eq!(new_column_checks([pending(), None]), Err(CatalogError::InvalidReference));
    }

    #[test]
    fn qualified_rename_reference_stops_before_binding_its_slot() {
        let refs = [
            RenameReference { renamed: false, qualified: false },
            RenameReference { renamed: true, qualified: true },
        ];
        let mut bound = Vec::new();
        let result = bind_renamed_check(refs, |slot| {
            bound.push(slot);
            Ok::<_, ()>(())
        });
        assert_eq!(result, Err(CatalogError::InvalidReference));
        assert_eq!(bound, [0]);
    }

    #[test]
    fn check_shape_prefers_subquery_over_aggregate_and_variable() {
        let shape = ExpressionShape {
            user_function: false,
            subquery: true,
            aggregate: true,
            pseudo_column: false,
            window_function: false,
            variable: true,
        };
        assert!(matches!(shape.validate(), Err(ShapeError::Subquery)));
    }

    #[test]
    fn generated_check_names_retry_until_distinct() {
        let parsed = parse(
            b"CREATE TABLE t (v INT, CHECK (v > 0) NOT ENFORCED)",
            SqlMode::default(),
            ParseMode::Sql,
            StackBounds {
                low: 0,
                high: usize::MAX,
            },
        )
        .unwrap_or_else(|_| panic!("invalid test SQL"));
        let table = parsed.root().create_table().unwrap();
        let syntax = table.elements[1].check_constraint().unwrap();
        let existing = [b"check_1".as_slice()];
        let mut candidates = [b"CHECK_1".as_slice(), b"check_2"].into_iter();
        let bound = CheckConstraint::bind(syntax, existing.into_iter(), || {
            candidates.next().map(Box::from).ok_or(())
        })
        .unwrap_or_else(|_| panic!("unused second name should bind"));
        assert_eq!(&*bound.name, b"check_2");
        assert!(bound.generated);
        assert!(!bound.enforced);
    }
}

#[cfg(test)]
mod check_publication_tests {
    use super::*;

    #[derive(Default)]
    struct Writer {
        fail_bind: bool,
        has_expression: bool,
        flags: Option<DefinitionFlags>,
        operations: Vec<&'static str>,
    }

    impl DefinitionWriter for Writer {
        type Error = &'static str;

        fn initialize(&mut self, _: &[u8]) -> Result<(), Self::Error> {
            self.operations.push("initialize");
            Ok(())
        }

        fn bind_expression(&mut self) -> Result<bool, Self::Error> {
            self.operations.push("bind expression");
            if self.fail_bind { Err("bad field") } else { Ok(self.has_expression) }
        }

        fn publish(&mut self, flags: DefinitionFlags) -> Result<(), Self::Error> {
            self.operations.push("publish");
            self.flags = Some(flags);
            Ok(())
        }
    }

    #[test]
    fn checks_publish_the_requested_enforcement_only_after_expression_binding() {
        let mut ready = Writer { has_expression: true, ..Default::default() };
        assert_eq!(install_definition(&mut ready, b"generated", true, false), Ok(()));
        assert_eq!(ready.flags, Some(DefinitionFlags {
            generated_name: true, enforcement: Enforcement::NotEnforced,
        }));
        assert_eq!(ready.operations, ["initialize", "bind expression", "publish"]);

        let mut missing = Writer::default();
        assert_eq!(install_definition(&mut missing, b"named", false, true), Err(InstallError::MissingExpression));
        assert_eq!(missing.flags, None);
        assert_eq!(missing.operations, ["initialize", "bind expression"]);

        let mut failed = Writer { fail_bind: true, ..Default::default() };
        assert_eq!(install_definition(&mut failed, b"named", false, true), Err(InstallError::Engine("bad field")));
        assert_eq!(failed.flags, None);
    }
}

#[cfg(test)]
mod rollback_tests {
    use super::*;

    #[derive(Default)]
    struct Service {
        refresh_error: bool,
        absent: bool,
        calls: Vec<&'static str>,
    }

    impl CheckRollbackService for Service {
        type Error = &'static str;

        fn prepare(&mut self, _: bool) -> Result<(), Self::Error> {
            self.calls.push("prepare");
            Ok(())
        }

        fn refresh(&mut self) -> Result<Option<ConstraintRollbackState>, Self::Error> {
            self.calls.push("refresh");
            if self.refresh_error {
                return Err("refresh");
            }
            let unchanged = ChangedFlag { modified: false, current: false };
            Ok((!self.absent).then_some(ConstraintRollbackState {
                enabled: unchanged, relied: unchanged, validated: unchanged,
            }))
        }

        fn drop_added(&mut self) -> Result<(), Self::Error> {
            self.calls.push("drop added");
            Ok(())
        }

        fn restore_state(&mut self, _: Option<bool>, _: Option<bool>, _: Option<bool>) -> Result<(), Self::Error> {
            self.calls.push("restore flags");
            Ok(())
        }

        fn before_submit(&mut self) {
            self.calls.push("before submit");
        }

        fn submit(&mut self) -> Result<(), Self::Error> {
            self.calls.push("submit");
            Ok(())
        }
    }

    #[test]
    fn only_a_prepared_compensation_for_a_visible_table_is_submitted() {
        let mut visible = Service::default();
        assert_eq!(execute_check_rollback(&mut visible, true, false), Ok(()));
        assert_eq!(visible.calls, ["prepare", "refresh", "drop added", "before submit", "submit"]);

        let mut hidden = Service::default();
        assert_eq!(execute_check_rollback(&mut hidden, false, true), Ok(()));
        assert_eq!(hidden.calls, ["prepare", "refresh", "restore flags", "before submit"]);

        let mut gone = Service { absent: true, ..Default::default() };
        assert_eq!(execute_check_rollback(&mut gone, true, false), Ok(()));
        assert_eq!(gone.calls, ["prepare", "refresh", "before submit"]);

        let mut failed = Service { refresh_error: true, ..Default::default() };
        assert_eq!(execute_check_rollback(&mut failed, true, false), Err("refresh"));
        assert_eq!(failed.calls, ["prepare", "refresh", "before submit"]);
    }

    #[test]
    fn rollback_drops_an_added_constraint_and_restores_only_changed_flags() {
        let on = ChangedFlag { modified: true, current: true };
        let off = ChangedFlag { modified: true, current: false };
        let unmodified = ChangedFlag { modified: false, current: true };
        assert_eq!(plan_constraint_rollback(true, on, off, unmodified), ConstraintRollback::DropAdded);
        assert_eq!(plan_constraint_rollback(false, off, unmodified, on),
            ConstraintRollback::RestoreState { enabled: Some(true), relied: None, validated: Some(false) });
    }
}

#[cfg(test)]
mod validation_probe_tests {
    use super::*;

    #[derive(Default)]
    struct Probe {
        query: Vec<u8>,
        row: bool,
        fail_prepare: bool,
        runs: usize,
        syncs: usize,
    }

    impl ValidationProbe for Probe {
        type Error = &'static str;

        fn prepare(&mut self, predicate: &[u8]) -> Result<(), Self::Error> {
            self.query.extend_from_slice(predicate);
            if self.fail_prepare { Err("prepare") } else { Ok(()) }
        }

        fn before_query(&mut self) {
            self.syncs += 1;
        }

        fn found_violation(&mut self) -> Result<bool, Self::Error> {
            self.runs += 1;
            Ok(self.row)
        }
    }

    #[test]
    fn first_row_maps_to_the_required_validation_diagnostic() {
        let mut probe = Probe { row: true, ..Default::default() };
        assert_eq!(validate_constraint(&mut probe, validation_kind(true, true, true), b"unused"),
                   Err(ValidationError::TableNotEmpty));
        assert_eq!(probe.query, b"1 != 1");
        assert_eq!(validate_constraint(&mut probe, validation_kind(false, false, true), b"n IS NOT NULL"),
                   Err(ValidationError::CheckViolated));
        assert_eq!(validate_constraint(&mut probe, validation_kind(false, false, false), b"n IS NOT NULL"),
                   Err(ValidationError::InvalidNull));
        probe.row = false;
        assert_eq!(validate_constraint(&mut probe, ValidationKind::Check, b"n>0"), Ok(()));
    }

    #[test]
    fn failed_preparation_signals_the_stage_without_running_a_query() {
        let mut probe = Probe { fail_prepare: true, ..Default::default() };
        assert_eq!(validate_constraint(&mut probe, ValidationKind::Check, b"n>0"),
                   Err(ValidationError::Engine("prepare")));
        assert_eq!(validate_constraint(&mut probe, ValidationKind::Check, b""),
                   Err(ValidationError::MissingPredicate));
        assert_eq!((probe.syncs, probe.runs), (2, 0));
    }
}

#[cfg(test)]
mod publication_tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Step {
        Copy(Option<u64>),
        Read(usize),
        Timeout,
        Hidden,
        Column,
        Mark(u64),
        Refresh,
        Nullable(u64),
        Sync,
        Publish,
    }

    struct Publisher {
        constraints: Vec<PublicationConstraint>,
        hidden_present: bool,
        named_present: bool,
        nullable: bool,
        failure: Option<Step>,
        steps: Vec<Step>,
    }

    impl Publisher {
        fn new(not_null: bool) -> Self {
            Self {
                constraints: vec![PublicationConstraint {
                    id: 22, not_null, validated: true, changes_validation: true,
                }],
                hidden_present: true, named_present: true, nullable: true, failure: None, steps: Vec::new(),
            }
        }

        fn visit(&mut self, step: Step) -> Result<(), Step> {
            self.steps.push(step);
            if self.failure == Some(step) { Err(step) } else { Ok(()) }
        }
    }

    impl ValidationPublisher for Publisher {
        type Error = Step;

        fn prepare(&mut self, added_id: Option<u64>) -> Result<usize, Step> {
            self.visit(Step::Copy(added_id))?;
            Ok(self.constraints.len())
        }

        fn constraint(&mut self, slot: usize) -> Option<PublicationConstraint> {
            self.steps.push(Step::Read(slot));
            self.constraints.get(slot).map(|constraint| PublicationConstraint { ..*constraint })
        }

        fn prepare_timeout(&mut self) -> Result<(), Step> {
            self.visit(Step::Timeout)
        }

        fn publish_hidden(&mut self) -> Result<bool, Step> {
            self.visit(Step::Hidden)?;
            Ok(self.hidden_present)
        }

        fn named_column(&mut self) -> Option<u64> {
            self.steps.push(Step::Column);
            Some(5)
        }

        fn mark_column_not_null(&mut self, id: u64) -> Result<(), Step> {
            self.visit(Step::Mark(id))
        }

        fn refresh_named(&mut self) -> Result<bool, Step> {
            self.visit(Step::Refresh)?;
            Ok(self.named_present)
        }

        fn is_column_nullable(&mut self, id: u64) -> Result<bool, Step> {
            self.visit(Step::Nullable(id))?;
            Ok(self.nullable)
        }

        fn before_named_publish(&mut self) {
            self.steps.push(Step::Sync);
        }

        fn publish_named(&mut self) -> Result<(), Step> {
            self.visit(Step::Publish)
        }
    }

    #[test]
    fn selects_the_task_constraint_and_routes_by_kind_and_visibility() {
        use Step::*;
        use ValidationOperation::*;
        let mut check = Publisher::new(false);
        assert_eq!(publish_validation(&mut check, Add, 91, false), Ok(()));
        assert_eq!(check.steps, [Copy(Some(91)), Read(0), Timeout]);

        let mut named = Publisher::new(true);
        named.constraints.insert(0, PublicationConstraint {
            id: 11, not_null: false, validated: true, changes_validation: true,
        });
        assert_eq!(publish_validation(&mut named, ChangeState, 22, false), Ok(()));
        assert_eq!(named.steps, [Copy(None), Read(0), Read(1), Timeout, Column, Mark(5), Refresh, Sync, Publish]);

        let mut hidden = Publisher::new(true);
        hidden.hidden_present = false;
        assert_eq!(publish_validation(&mut hidden, Other, 22, true), Err(PublicationError::HiddenTableMissing));
        assert_eq!(hidden.steps, [Copy(None), Read(0), Timeout, Hidden]);
    }

    #[test]
    fn a_named_constraint_can_disappear_only_if_the_column_is_already_not_null() {
        use Step::*;
        use ValidationOperation::ChangeState;
        for (nullable, expected) in [(true, Err(PublicationError::ConstraintMissing)), (false, Ok(()))] {
            let mut publisher = Publisher::new(true);
            publisher.named_present = false;
            publisher.nullable = nullable;
            assert_eq!(publish_validation(&mut publisher, ChangeState, 22, false), expected);
            assert_eq!(publisher.steps, [Copy(None), Read(0), Timeout, Column, Mark(5), Refresh, Nullable(5), Sync]);
        }

        let mut failed = Publisher::new(true);
        failed.failure = Some(Refresh);
        assert_eq!(publish_validation(&mut failed, ChangeState, 22, false), Err(PublicationError::Named(Refresh)));
        assert_eq!(failed.steps, [Copy(None), Read(0), Timeout, Column, Mark(5), Refresh, Sync]);
    }
}
