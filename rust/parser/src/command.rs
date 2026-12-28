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
    ast::{
        TransactionAccess, TransactionIsolation,
        TransactionSetting, VariableScope,
    },
    node::{Kind, Node},
};

#[derive(Clone, Copy)]
pub enum RelationLockMode {
    AccessShare,
    RowShare,
    RowExclusive,
    ShareUpdateExclusive,
    Share,
    ShareRowExclusive,
    Exclusive,
    AccessExclusive,
}

pub struct RelationLock<'a> {
    targets: &'a [Node],
    pub mode: RelationLockMode,
    pub nowait: bool,
}

impl<'a> RelationLock<'a> {
    pub fn targets(&self) -> impl Iterator<Item = (crate::TableNameSyntax<'a>, bool)> + '_ {
        self.targets.iter().map(|n| (crate::TableNameSyntax::from_relation(n), n.value != 0))
    }
}

impl Node {
    pub fn local_identity(&self) -> bool {
        matches!(self.kind, Kind::PgSetRole | Kind::PgSetAuthorization) && self.value != 0
    }

    pub fn relation_lock(&self) -> Option<RelationLock<'_>> {
        if self.kind != Kind::LockRelation {
            return None;
        }
        use RelationLockMode::*;
        let modes = [
            AccessShare, RowShare, RowExclusive, ShareUpdateExclusive,
            Share, ShareRowExclusive, Exclusive, AccessExclusive,
        ];
        Some(RelationLock {
            targets: &self.children,
            mode: modes[(self.value >> 1) as usize],
            nowait: self.value & 1 != 0,
        })
    }
}

impl Node {
    pub fn is_start_transaction(&self) -> bool {
        self.kind == Kind::Begin && self.value == 1
    }

    pub fn begin_settings(&self) -> Option<TransactionSetting> {
        if self.kind != Kind::Begin { return None; }
        let [option] = self.children.as_slice() else { return None };
        let scope = VariableScope::Default;
        let access = match option.kind {
            Kind::TransactionCharacteristics => return Some(transaction_modes(scope, option)),
            Kind::ReadOnly => TransactionAccess::ReadOnly,
            Kind::ReadWrite => TransactionAccess::ReadWrite,
            _ => return None,
        };
        Some(TransactionSetting { scope, access, isolation: TransactionIsolation::Default, deferrable: None })
    }

    pub fn constraint_settings(&self) -> Option<(&[Node], bool)> {
        (self.kind == Kind::SetConstraints).then_some((&self.children, self.value != 0))
    }

    pub fn transaction_settings(&self) -> Option<TransactionSetting> {
        (self.kind == Kind::SetTransaction).then(|| transaction_setting(self))
    }

}

pub(crate) fn transaction_setting(statement: &Node) -> TransactionSetting {
    let scope = match statement.children[0].value {
        2 => VariableScope::Session,
        _ => VariableScope::Default,
    };
    transaction_modes(scope, &statement.children[1])
}

fn transaction_modes(scope: VariableScope, options: &Node) -> TransactionSetting {
    let characteristics = &options.children;
    TransactionSetting {
        scope,
        deferrable: characteristics.get(2).filter(|node| node.kind != Kind::Missing).map(|node| node.value != 0),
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

pub struct ConfigurationSyntax<'a> {
    pub name: &'a [u8],
    pub action: ConfigurationAction<'a>,
}

pub enum ConfigurationAction<'a> {
    Set { value: &'a Node },
    Reset,
}

impl Node {
    pub fn configuration(&self) -> Option<impl Iterator<Item = ConfigurationSyntax<'_>>> {
        matches!(self.kind, Kind::SetConfig | Kind::ResetConfig).then(|| {
            configuration_assignments(self).iter().map(|assignment| {
                let action = if self.kind == Kind::SetConfig {
                    ConfigurationAction::Set {
                        value: configuration_value(assignment),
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
pub fn setting_assignments(statement: &Node) -> &[Node] {
    &statement.children
}

#[derive(Clone, Copy)]
pub struct TableReference<'sql> {
    pub schema: Option<&'sql [u8]>,
    pub name: &'sql [u8],
}

impl<'sql> TableReference<'sql> {
    pub fn from_relations(nodes: &'sql [Node]) -> Vec<Self> {
        nodes.iter().map(|node| crate::TableNameSyntax::from_relation(node).into()).collect()
    }
}

impl<'sql> From<crate::TableNameSyntax<'sql>> for TableReference<'sql> {
    fn from(table: crate::TableNameSyntax<'sql>) -> Self {
        Self::from(&table)
    }
}

impl<'sql> From<&crate::TableNameSyntax<'sql>> for TableReference<'sql> {
    fn from(table: &crate::TableNameSyntax<'sql>) -> Self {
        Self { schema: table.schema.map(Node::as_text), name: table.table.as_text() }
    }
}

impl<'sql> From<&crate::query::NamedTable<'sql>> for TableReference<'sql> {
    fn from(table: &crate::query::NamedTable<'sql>) -> Self {
        Self { schema: table.schema.map(Node::as_text), name: table.name.as_text() }
    }
}
