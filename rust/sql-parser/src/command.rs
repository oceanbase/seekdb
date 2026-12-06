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

use crate::{
    bridge::ffi::{
        CacheKind, DiagnosticsParameter, ShowFilter, TransactionAccess, TransactionIsolation,
        TransactionSetting, TransactionOptions, VariableScope,
    },
    node::{Kind, Node},
};

pub(crate) fn prepared_source(node: &Node) -> &Node {
    &node.children[0]
}

pub(crate) fn execution_arguments(node: &Node) -> &[Node] {
    &node.children
}

pub struct TableLockInput<'a> {
    pub table: &'a Node,
    pub write: bool,
}

pub struct TableLocks<'a>(std::slice::Iter<'a, Node>);

impl<'a> Iterator for TableLocks<'a> {
    type Item = TableLockInput<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let lock = self.0.next()?;
        Some(TableLockInput { table: &lock.children[0], write: lock.value != 0 })
    }
}

pub enum TableLockSyntax<'a> {
    Lock(TableLocks<'a>),
    Unlock,
}

pub struct SessionKillSyntax<'a> {
    pub target: &'a Node,
    pub query_only: bool,
}

impl Node {
    pub fn table_lock_command(&self) -> Option<TableLockSyntax<'_>> {
        match self.kind {
            Kind::LockTables => Some(TableLockSyntax::Lock(TableLocks(self.children.iter()))),
            Kind::UnlockTables => Some(TableLockSyntax::Unlock),
            _ => None,
        }
    }

    pub fn kill_session(&self) -> Option<SessionKillSyntax<'_>> {
        (self.kind == Kind::Kill).then(|| SessionKillSyntax {
            target: &self.children[1],
            query_only: self.children[0].value != 0,
        })
    }
}

pub(crate) fn transaction_options(node: &Node) -> TransactionOptions {
    let mut options = TransactionOptions {
        consistent_snapshot: false,
        access: TransactionAccess::Default,
    };
    for option in &node.children {
        match option.kind {
            Kind::ConsistentSnapshot => options.consistent_snapshot = true,
            Kind::ReadOnly => options.access = TransactionAccess::ReadOnly,
            Kind::ReadWrite => options.access = TransactionAccess::ReadWrite,
            _ => {}
        }
    }
    options
}

pub(crate) fn transaction_setting(statement: &Node) -> TransactionSetting {
    let characteristics = &statement.children[1].children;
    TransactionSetting {
        scope: match statement.children[0].value {
            1 => VariableScope::Global,
            2 => VariableScope::Session,
            _ => VariableScope::Default,
        },
        access: if characteristics[0].kind == Kind::Missing {
            TransactionAccess::Default
        } else if characteristics[0].value == 2 {
            TransactionAccess::ReadOnly
        } else {
            TransactionAccess::ReadWrite
        },
        isolation: if characteristics[1].kind == Kind::Missing {
            TransactionIsolation::Default
        } else {
            match characteristics[1].value {
                0 => TransactionIsolation::ReadUncommitted,
                1 => TransactionIsolation::ReadCommitted,
                2 => TransactionIsolation::RepeatableRead,
                3 => TransactionIsolation::Serializable,
                _ => unreachable!(),
            }
        },
    }
}

pub(crate) fn empty_query_has_comment(statement: &Node) -> bool {
    statement.value != 0
}
pub(crate) fn freeze_is_major(statement: &Node) -> bool {
    statement.children[0].value == 1
}
pub(crate) fn freeze_tablet_id(statement: &Node) -> &Node {
    &statement.children[2]
}

pub enum FreezeTarget {
    All,
    Tablet(u64),
    Invalid,
}

pub struct FreezeSyntax {
    pub major: bool,
    pub target: FreezeTarget,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoleTransition {
    ToStandby,
    ToPrimary,
    FailoverToPrimary,
}

pub struct RoleTransitionSyntax {
    pub operation: RoleTransition,
    pub verify: bool,
}

pub enum TracepointOption<'a> {
    Name(&'a [u8]),
    Number(i64),
    Occurrence(i64),
    Frequency(Option<i64>),
    Error(i64),
    Condition(i64),
}

impl Node {
    pub fn freeze(&self) -> Option<FreezeSyntax> {
        (self.kind == Kind::Freeze).then(|| {
            let tablet = freeze_tablet_id(self);
            let target = match tablet.kind {
                Kind::Missing => FreezeTarget::All,
                Kind::Int | Kind::Uint | Kind::SampleInt => FreezeTarget::Tablet(tablet.value),
                _ => FreezeTarget::Invalid,
            };
            FreezeSyntax { major: freeze_is_major(self), target }
        })
    }

    pub fn role_transition(&self) -> Option<RoleTransitionSyntax> {
        let operation = match self.kind {
            Kind::SwitchoverToStandby => RoleTransition::ToStandby,
            Kind::SwitchoverToPrimary => RoleTransition::ToPrimary,
            Kind::ActivateStandby => RoleTransition::FailoverToPrimary,
            _ => return None,
        };
        Some(RoleTransitionSyntax { operation, verify: role_switch_verify(self) })
    }

    pub fn tracepoint(&self) -> Option<impl Iterator<Item = TracepointOption<'_>>> {
        (self.kind == Kind::SetTracepoint).then(|| tracepoint_options(self).iter().map(|option| {
            let value = tracepoint_value(option);
            let number = value.value as i64;
            match option.kind {
                Kind::TracepointName => TracepointOption::Name(value.as_text()),
                Kind::TracepointNumber => TracepointOption::Number(number),
                Kind::TracepointOccurrence => TracepointOption::Occurrence(number),
                Kind::TracepointFrequency => TracepointOption::Frequency((value.kind == Kind::Int).then_some(number)),
                Kind::TracepointError => TracepointOption::Error(number),
                Kind::TracepointMatch => TracepointOption::Condition(number),
                _ => unreachable!(),
            }
        }))
    }

    pub fn cancel_task_id(&self) -> Option<&[u8]> {
        (self.kind == Kind::CancelTask).then(|| self.children[0].as_text())
    }
}

fn cache_flush_kind(statement: &Node) -> CacheKind {
    match statement.children[0].text.as_str() {
        "plan" => CacheKind::Plan,
        "pl" => CacheKind::Procedure,
        "ps" => CacheKind::PreparedStatement,
        "lib" => CacheKind::Library,
        _ => unreachable!(),
    }
}
pub(crate) fn role_switch_verify(statement: &Node) -> bool {
    statement.value != 0
}
fn cache_flush_has_namespace(statement: &Node) -> bool {
    statement.children[1].kind != Kind::Missing
}
fn cache_flush_namespace(statement: &Node) -> &[u8] {
    statement.children[1].children[0].text.as_bytes()
}
fn cache_flush_filter_value(statement: &Node) -> &Node {
    &statement.children[2].children[0]
}
fn cache_flush_has_databases(statement: &Node) -> bool {
    statement.children[3].kind != Kind::Missing
}
fn cache_flush_databases(statement: &Node) -> &[u8] {
    statement.children[3].children[0].text.as_bytes()
}
fn kv_cache_has_name(statement: &Node) -> bool {
    statement.children[0].kind != Kind::Missing
}
fn kv_cache_name(statement: &Node) -> &[u8] {
    statement.children[0].children[0].text.as_bytes()
}
pub enum CacheSelector<'a> {
    All,
    SqlId(&'a [u8]),
    SchemaId(&'a Node),
}

pub enum CacheSyntax<'a> {
    Sql {
        cache: CacheKind,
        namespace: Option<&'a [u8]>,
        selector: CacheSelector<'a>,
        databases: Option<&'a [u8]>,
    },
    KeyValue(Option<&'a [u8]>),
    DagWarnings,
}

impl Node {
    pub fn cache_command(&self) -> Option<CacheSyntax<'_>> {
        match self.kind {
            Kind::FlushCache => Some(CacheSyntax::Sql {
                cache: cache_flush_kind(self),
                namespace: cache_flush_has_namespace(self).then(|| cache_flush_namespace(self)),
                selector: match self.children[2].kind {
                    Kind::Missing => CacheSelector::All,
                    Kind::SqlId => CacheSelector::SqlId(cache_flush_filter_value(self).as_text()),
                    Kind::SchemaId => CacheSelector::SchemaId(cache_flush_filter_value(self)),
                    _ => unreachable!(),
                },
                databases: cache_flush_has_databases(self).then(|| cache_flush_databases(self)),
            }),
            Kind::FlushKvCache => Some(CacheSyntax::KeyValue(
                kv_cache_has_name(self).then(|| kv_cache_name(self)),
            )),
            Kind::FlushDagWarnings => Some(CacheSyntax::DagWarnings),
            _ => None,
        }
    }
}

pub struct ConfigurationSyntax<'a> {
    pub name: &'a [u8],
    pub action: ConfigurationAction<'a>,
}

pub enum ConfigurationAction<'a> {
    Set { value: &'a Node, comment: &'a [u8] },
    Reset,
}

impl Node {
    pub fn configuration(&self) -> Option<impl Iterator<Item = ConfigurationSyntax<'_>>> {
        matches!(self.kind, Kind::SetConfig | Kind::ResetConfig).then(|| {
            configuration_assignments(self).iter().map(|assignment| {
                let action = if self.kind == Kind::SetConfig {
                    ConfigurationAction::Set {
                        value: configuration_value(assignment),
                        comment: configuration_comment(assignment),
                    }
                } else {
                    ConfigurationAction::Reset
                };
                ConfigurationSyntax { name: configuration_name(assignment), action }
            })
        })
    }
}

pub(crate) fn configuration_assignments(statement: &Node) -> &[Node] {
    &statement.children[0].children
}
pub(crate) fn configuration_name(assignment: &Node) -> &[u8] {
    assignment.children[0].text.as_bytes()
}
pub(crate) fn configuration_value(assignment: &Node) -> &Node {
    &assignment.children[1]
}
pub(crate) fn configuration_comment(assignment: &Node) -> &[u8] {
    assignment.children[2].text.as_bytes()
}
pub(crate) fn tracepoint_options(statement: &Node) -> &[Node] {
    &statement.children[0].children
}
pub(crate) fn tracepoint_value(option: &Node) -> &Node {
    &option.children[0]
}

pub(crate) fn show_full(statement: &Node) -> bool {
    match statement.kind {
        Kind::ShowTables => statement.children[2].value & 1 != 0,
        Kind::ShowColumns | Kind::ShowProcesslist => statement.children[0].value & 1 != 0,
        _ => false,
    }
}
pub(crate) fn show_database_status(statement: &Node) -> bool {
    statement.value != 0
}
pub(crate) fn show_count(statement: &Node) -> bool {
    matches!(statement.kind, Kind::ShowWarnings | Kind::ShowErrors) && statement.value != 0
}
pub(crate) fn show_extended(statement: &Node) -> bool {
    match statement.kind {
        Kind::ShowTables => statement.children[2].value & 2 != 0,
        Kind::ShowColumns => statement.children[0].value & 2 != 0,
        Kind::ShowIndexes => statement.children[3].value != 0,
        _ => false,
    }
}
pub(crate) fn show_global(statement: &Node) -> bool {
    matches!(statement.kind, Kind::ShowVariables | Kind::ShowStatus) && statement.children[0].value == 1
}
pub(crate) fn show_if_not_exists(statement: &Node) -> bool {
    statement.kind == Kind::ShowCreateDatabase && statement.children[0].kind != Kind::Missing
}
fn show_database_clause(statement: &Node) -> Option<&Node> {
    let database = match statement.kind {
        Kind::ShowTables | Kind::ShowTableStatus | Kind::ShowProcedureStatus
        | Kind::ShowFunctionStatus | Kind::ShowTriggers => &statement.children[0],
        Kind::ShowColumns => &statement.children[2],
        Kind::ShowIndexes => &statement.children[1],
        Kind::ShowCreateDatabase => return Some(&statement.children[1]),
        _ => return None,
    };
    if database.kind == Kind::Missing {
        None
    } else {
        Some(&database.children[0])
    }
}
pub(crate) fn show_has_database(statement: &Node) -> bool {
    show_database_clause(statement).is_some()
}
pub(crate) fn show_database(statement: &Node) -> &Node {
    show_database_clause(statement).unwrap()
}
pub(crate) fn show_object(statement: &Node) -> &Node {
    &statement.children[usize::from(statement.kind == Kind::ShowColumns)]
}
pub(crate) fn check_tables(statement: &Node) -> &[Node] {
    &statement.children
}
fn show_condition(statement: &Node) -> Option<&Node> {
    let condition = match statement.kind {
        Kind::ShowTables | Kind::ShowTableStatus | Kind::ShowVariables | Kind::ShowStatus
        | Kind::ShowProcedureStatus | Kind::ShowFunctionStatus | Kind::ShowTriggers => {
            &statement.children[1]
        }
        Kind::ShowColumns => &statement.children[3],
        Kind::ShowIndexes => &statement.children[2],
        Kind::ShowParameters | Kind::ShowCharset | Kind::ShowCollation | Kind::ShowDatabases | Kind::ShowTrace => {
            &statement.children[0]
        }
        _ => return None,
    };
    if condition.kind == Kind::Missing {
        None
    } else {
        Some(condition)
    }
}
pub(crate) fn show_filter(statement: &Node) -> ShowFilter {
    match show_condition(statement).map(|condition| condition.kind) {
        None => ShowFilter::None,
        Some(Kind::Where) => ShowFilter::Where,
        Some(Kind::LikeClause) => ShowFilter::Like,
        _ => unreachable!(),
    }
}
pub(crate) fn show_trace_format(statement: &Node) -> &[u8] {
    statement.children[1].text.as_bytes()
}
pub(crate) fn show_runtime_selector(statement: &Node) -> crate::bridge::ffi::RuntimeSelector<'_> {
    let selector = &statement.children[1];
    crate::bridge::ffi::RuntimeSelector {
        marker: selector.text.as_bytes(),
        target: selector.children.first().map_or(&[][..], |target| target.text.as_bytes()),
    }
}
pub(crate) fn show_filter_expression(statement: &Node) -> &Node {
    &show_condition(statement).unwrap().children[0]
}
pub(crate) fn show_like_pattern(statement: &Node) -> &Node {
    &show_condition(statement).unwrap().children[0]
}
pub(crate) fn show_like_escape(statement: &Node) -> &Node {
    &show_condition(statement).unwrap().children[1]
}
pub(crate) fn show_has_account(statement: &Node) -> bool {
    statement.children[0].kind != Kind::Missing
}
pub(crate) fn show_account_name(statement: &Node) -> &[u8] {
    statement.children[0].children[0].text.as_bytes()
}
pub(crate) fn show_account_has_host(statement: &Node) -> bool {
    statement.children[0].children[1].kind != Kind::Missing
}
pub(crate) fn show_account_host(statement: &Node) -> &[u8] {
    statement.children[0].children[1].text.as_bytes()
}
pub(crate) fn show_has_limit(statement: &Node) -> bool {
    statement.children[0].kind != Kind::Missing
}
pub(crate) fn show_limit_offset(statement: &Node) -> u64 {
    statement.children[0].children[0].value
}
pub(crate) fn show_limit_count(statement: &Node) -> u64 {
    statement.children[0].children[1].value
}

#[derive(Clone, Copy)]
pub enum GlobalAssignmentScope {
    Global,
    Session,
}

pub enum GlobalVariableSyntax {
    Assignments(Vec<GlobalAssignmentScope>),
    Transaction { isolation: bool, access: bool },
}

impl Node {
    pub fn global_variable_settings(&self) -> Option<GlobalVariableSyntax> {
        match self.kind {
            Kind::VariableSet
                if self.children.iter().any(|setting| {
                    setting.kind == Kind::VariableValue
                        && setting_scope(setting) == VariableScope::Global
                }) =>
            {
                Some(GlobalVariableSyntax::Assignments(
                    self.children
                        .iter()
                        .map(|setting| {
                            if setting.kind == Kind::VariableValue
                                && setting_scope(setting) == VariableScope::Global
                            {
                                GlobalAssignmentScope::Global
                            } else {
                                GlobalAssignmentScope::Session
                            }
                        })
                        .collect(),
                ))
            }
            Kind::SetTransaction => {
                let setting = transaction_setting(self);
                (setting.scope == VariableScope::Global).then_some(
                    GlobalVariableSyntax::Transaction {
                        isolation: setting.isolation != TransactionIsolation::Default,
                        access: setting.access != TransactionAccess::Default,
                    },
                )
            }
            _ => None,
        }
    }
}

pub fn setting_assignments(statement: &Node) -> &[Node] {
    &statement.children
}

pub fn setting_target_value(assignment: &Node) -> Option<(&Node, &Node)> {
    match (assignment.kind, assignment.children.as_slice()) {
        (Kind::VariableValue, [target, value]) => Some((target, value)),
        _ => None,
    }
}

pub fn set_names(statement: &Node) -> Option<(&[u8], Option<&[u8]>)> {
    if statement.kind != Kind::VariableSet {
        return None;
    }
    let [assignment] = setting_assignments(statement) else {
        return None;
    };
    if assignment.kind != Kind::SetNames {
        return None;
    }
    Some((
        setting_charset(assignment).as_text(),
        setting_has_collation(assignment).then(|| setting_collation(assignment).as_text()),
    ))
}

pub fn setting_scope(assignment: &Node) -> VariableScope {
    match assignment.value {
        1 => VariableScope::Global,
        2 => VariableScope::Session,
        _ => VariableScope::Default,
    }
}

pub(crate) fn setting_charset(statement: &Node) -> &Node {
    &statement.children[0]
}

pub(crate) fn setting_has_collation(statement: &Node) -> bool {
    statement.kind == Kind::SetNames && statement.children[1].kind != Kind::Missing
}

pub(crate) fn setting_collation(statement: &Node) -> &Node {
    &statement.children[1]
}

pub(crate) fn diagnostics_stacked(statement: &Node) -> bool {
    statement.children[1].value == 0
}

pub(crate) fn diagnostics_has_condition(statement: &Node) -> bool {
    statement.children[2].kind != Kind::Missing
}

pub(crate) fn diagnostics_condition(statement: &Node) -> &Node {
    &statement.children[2]
}

pub(crate) fn diagnostics_items(statement: &Node) -> &[Node] {
    &statement.children[3].children
}

pub(crate) fn diagnostics_target(item: &Node) -> &Node {
    &item.children[0]
}

pub(crate) fn diagnostics_item_name(item: &Node) -> &[u8] {
    item.children[1].text.as_bytes()
}

pub(crate) fn diagnostics_parameter(parameter: &Node) -> DiagnosticsParameter {
    let local_index = parameter.text.as_str().strip_prefix(':').and_then(|name| name.parse::<i64>().ok());
    match local_index {
        Some(local_index) if local_index >= 0 => DiagnosticsParameter {
            valid: true,
            bind_index: crate::expression::placeholder_index(parameter),
            local_index,
        },
        _ => DiagnosticsParameter { valid: false, bind_index: 0, local_index: 0 },
    }
}
