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

use sql_parser::{AccountPrincipal, Node};

pub(crate) const DEFAULT_HOST: &[u8] = b"%";

#[derive(Clone)]
pub struct Account {
    pub name: Box<[u8]>,
    pub host: Box<[u8]>,
}

pub struct AccountFact {
    pub current: Option<Account>,
    pub system: bool,
}

/// Facts returned in input order from a single statement catalog snapshot.
pub struct AccountFacts<E> {
    pub actor_is_system: bool,
    pub targets: Vec<Result<AccountFact, E>>,
}

pub trait AccountCatalog {
    type Error;

    fn read_accounts(
        &mut self,
        principals: &[AccountPrincipal<'_>],
    ) -> Result<AccountFacts<Self::Error>, Self::Error>;
}

pub enum BindError<E> {
    Catalog(E),
    MissingFacts,
    EmptyName(Box<[u8]>),
    SystemAccount,
}

pub struct AccountLock {
    accounts: Vec<Account>,
    locked: bool,
}

pub enum LockOutcome {
    AllFailed,
    FailedAccounts(Vec<usize>),
}

pub enum LockError<E> {
    Service(E),
    AccountFailure(Vec<u8>),
    InvalidAccountIndex,
}

/// Apply the requested changes against the authoritative account catalog.
/// Some accounts may change even when others fail.
pub trait AccountLockService {
    type Error;

    fn change_lock(
        &mut self,
        accounts: &[Account],
        locked: bool,
    ) -> Result<LockOutcome, Self::Error>;
}

impl AccountLock {
    pub fn bind<C: AccountCatalog>(
        node: &Node,
        catalog: &mut C,
    ) -> Result<Option<Self>, BindError<C::Error>> {
        let Some(syntax) = node.account_lock() else {
            return Ok(None);
        };
        let principals: Vec<_> = syntax.accounts().collect();
        let facts = catalog
            .read_accounts(&principals)
            .map_err(BindError::Catalog)?;
        if principals.len() != facts.targets.len() {
            return Err(BindError::MissingFacts);
        }

        let mut accounts = Vec::with_capacity(principals.len());
        for (principal, fact) in principals.into_iter().zip(facts.targets) {
            if let AccountPrincipal::Named { name, host } = principal {
                if name.is_empty() {
                    return Err(BindError::EmptyName(host.unwrap_or(DEFAULT_HOST).into()));
                }
            }
            let fact = fact.map_err(BindError::Catalog)?;
            let account = match principal {
                AccountPrincipal::Current => fact.current.ok_or(BindError::MissingFacts)?,
                AccountPrincipal::Named { name, host } => Account {
                    name: name.into(),
                    host: host.unwrap_or(DEFAULT_HOST).into(),
                },
            };
            if account.name.is_empty() {
                return Err(BindError::EmptyName(account.host));
            }
            if fact.system && !facts.actor_is_system {
                return Err(BindError::SystemAccount);
            }
            accounts.push(account);
        }
        Ok(Some(Self {
            accounts,
            locked: syntax.locked,
        }))
    }

    pub fn execute<S: AccountLockService>(
        &self,
        service: &mut S,
    ) -> Result<(), LockError<S::Error>> {
        let outcome = service
            .change_lock(&self.accounts, self.locked)
            .map_err(LockError::Service)?;
        let mut message = Vec::new();
        match outcome {
            LockOutcome::AllFailed => {
                for account in &self.accounts {
                    append_account(&mut message, account);
                }
            }
            LockOutcome::FailedAccounts(indices) => {
                for index in indices {
                    let account = self
                        .accounts
                        .get(index)
                        .ok_or(LockError::InvalidAccountIndex)?;
                    append_account(&mut message, account);
                }
            }
        }
        if message.is_empty() {
            Ok(())
        } else {
            Err(LockError::AccountFailure(message))
        }
    }
}

pub(crate) fn append_account(message: &mut Vec<u8>, account: &Account) {
    if !message.is_empty() {
        message.push(b',');
    }
    message.push(b'\'');
    message.extend_from_slice(before_nul(&account.name));
    message.extend_from_slice(b"'@'");
    message.extend_from_slice(before_nul(&account.host));
    message.push(b'\'');
}

fn before_nul(bytes: &[u8]) -> &[u8] {
    bytes.split(|&byte| byte == 0).next().unwrap_or_default()
}
