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

use crate::account_lock::{append_account, Account};
use sql_parser::{AccountMutationKind, AccountMutationSyntax, Node};

pub enum CatalogAccount {
    Missing,
    Ordinary,
    Reserved,
    System,
    Invalid,
}

pub struct AccountRecord<E> {
    pub identity: Result<Account, E>,
    pub reserved_restore_name: bool,
    pub catalog: Result<CatalogAccount, E>,
}

pub struct AccountSnapshot<E> {
    pub actor_is_system: bool,
    pub actor_is_valid: bool,
    pub inner_session: bool,
    pub accounts: Vec<AccountRecord<E>>,
}

pub trait AccountMutationCatalog {
    type Error;
    fn read_accounts(&mut self, syntax: &AccountMutationSyntax<'_>)
        -> AccountSnapshot<Self::Error>;
}

pub enum BindError<E> {
    Catalog(E),
    InvalidCatalog,
    InvalidArgument,
    ReservedAccount,
    SystemAccount,
    EmptyRole,
}

#[derive(Clone, Copy)]
pub enum DropKind {
    User,
    Role,
}

pub struct Rename {
    pub source: Account,
    pub destination: Account,
}

pub enum AccountMutation {
    CreateRole {
        roles: Vec<Account>,
        if_not_exists: bool,
    },
    Drop {
        accounts: Vec<Account>,
        kind: DropKind,
        if_exists: bool,
    },
    Rename(Vec<Rename>),
}

pub struct AccountWrite<E> {
    pub outcome: Result<(), E>,
    pub failed: Vec<i64>,
}

pub trait AccountMutationService {
    type Error;

    fn create_roles(&mut self, roles: &[Account], if_not_exists: bool) -> Result<(), Self::Error>;
    fn drop_accounts(
        &mut self,
        accounts: &[Account],
        kind: DropKind,
    ) -> Result<AccountWrite<Self::Error>, Self::Error>;
    fn rename_accounts(
        &mut self,
        pairs: &[Rename],
    ) -> Result<AccountWrite<Self::Error>, Self::Error>;
}

pub enum AccountMutationError<E> {
    Service(E),
    InvalidFailureIndex,
    Failed(Vec<u8>),
}

impl AccountMutation {
    pub fn bind<C: AccountMutationCatalog>(
        statement: &Node,
        catalog: &mut C,
        max_name_len: usize,
    ) -> Result<Option<Self>, BindError<C::Error>> {
        let Some(syntax) = statement.account_mutation() else {
            return Ok(None);
        };
        let snapshot = catalog.read_accounts(&syntax);
        if snapshot.accounts.len() != syntax.accounts.len() {
            return Err(BindError::InvalidCatalog);
        }
        let AccountSnapshot {
            actor_is_system,
            actor_is_valid,
            inner_session,
            accounts,
        } = snapshot;
        let request = match syntax.kind {
            AccountMutationKind::CreateRole { if_not_exists } => {
                let mut roles = Vec::with_capacity(accounts.len());
                for entry in accounts {
                    let mut role = entry.identity.map_err(BindError::Catalog)?;
                    if entry.reserved_restore_name && !inner_session {
                        return Err(BindError::ReservedAccount);
                    }
                    let Some(first) = role.name.iter().position(|&byte| byte != b' ') else {
                        return Err(BindError::EmptyRole);
                    };
                    let last = role.name.iter().rposition(|&byte| byte != b' ').unwrap();
                    if first != 0 || last + 1 != role.name.len() {
                        role.name = role.name[first..=last].into();
                    }
                    roles.push(role);
                }
                Self::CreateRole {
                    roles,
                    if_not_exists,
                }
            }
            AccountMutationKind::Drop { role, if_exists } => {
                let kind = if role { DropKind::Role } else { DropKind::User };
                let mut resolved = Vec::with_capacity(accounts.len());
                for entry in accounts {
                    let account = entry.identity.map_err(BindError::Catalog)?;
                    match entry.catalog.map_err(BindError::Catalog)? {
                        CatalogAccount::Reserved | CatalogAccount::System => {
                            return Err(BindError::ReservedAccount);
                        }
                        CatalogAccount::Ordinary if !role && !actor_is_valid => {
                            return Err(BindError::InvalidCatalog);
                        }
                        CatalogAccount::Invalid if !role => return Err(BindError::InvalidCatalog),
                        _ => {}
                    }
                    resolved.push(account);
                }
                Self::Drop {
                    accounts: resolved,
                    kind,
                    if_exists,
                }
            }
            AccountMutationKind::Rename => {
                let mut pairs = Vec::with_capacity(accounts.len() / 2);
                let mut accounts = accounts.into_iter();
                while let Some(from) = accounts.next() {
                    let to = accounts.next().ok_or(BindError::InvalidCatalog)?;
                    let source = from.identity.map_err(BindError::Catalog)?;
                    let destination = to.identity.map_err(BindError::Catalog)?;
                    if from.reserved_restore_name || to.reserved_restore_name {
                        return Err(BindError::ReservedAccount);
                    }
                    if source.name.len() > max_name_len || destination.name.len() > max_name_len {
                        return Err(BindError::InvalidArgument);
                    }
                    if !actor_is_valid || source.name.is_empty() {
                        return Err(BindError::InvalidCatalog);
                    }
                    match from.catalog.map_err(BindError::Catalog)? {
                        CatalogAccount::Invalid => return Err(BindError::InvalidCatalog),
                        CatalogAccount::System if !actor_is_system => {
                            return Err(BindError::SystemAccount)
                        }
                        _ => {}
                    }
                    pairs.push(Rename {
                        source,
                        destination,
                    });
                }
                Self::Rename(pairs)
            }
        };
        Ok(Some(request))
    }

    pub fn execute<S: AccountMutationService>(
        &self,
        service: &mut S,
    ) -> Result<Vec<Vec<u8>>, AccountMutationError<S::Error>> {
        use AccountMutationError::Service;
        match self {
            Self::CreateRole {
                roles,
                if_not_exists,
            } => {
                service
                    .create_roles(roles, *if_not_exists)
                    .map_err(Service)?;
            }
            Self::Drop {
                accounts,
                kind,
                if_exists,
            } => {
                let result = service.drop_accounts(accounts, *kind).map_err(Service)?;
                if result.failed.is_empty() {
                    result.outcome.map_err(Service)?;
                } else if *if_exists {
                    return result
                        .failed
                        .into_iter()
                        .map(|index| {
                            let mut message = Vec::new();
                            append_account(&mut message, account_at(accounts, index)?);
                            Ok(message)
                        })
                        .collect();
                } else {
                    let mut message = Vec::new();
                    for index in result.failed {
                        append_account(&mut message, account_at(accounts, index)?);
                    }
                    return Err(AccountMutationError::Failed(message));
                }
            }
            Self::Rename(pairs) => {
                let result = service.rename_accounts(pairs).map_err(Service)?;
                let mut message = Vec::new();
                if result.outcome.is_err() {
                    for pair in pairs {
                        append_account(&mut message, &pair.source);
                    }
                } else {
                    for index in result.failed {
                        append_account(&mut message, &account_at(pairs, index)?.source);
                    }
                }
                if !message.is_empty() {
                    return Err(AccountMutationError::Failed(message));
                }
            }
        }
        Ok(Vec::new())
    }
}

fn account_at<T, E>(accounts: &[T], index: i64) -> Result<&T, AccountMutationError<E>> {
    usize::try_from(index)
        .ok()
        .and_then(|index| accounts.get(index))
        .ok_or(AccountMutationError::InvalidFailureIndex)
}
