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

use crate::account_lock::Account;
use crate::user_creation::{ConnectionLimits, LimitKind, TlsPolicy};
use sql_parser::{Node, TlsField, TlsMode};

pub trait PasswordCatalog {
    type Error;

    fn normalize(&mut self, account: &Node) -> Result<Account, Self::Error>;
    fn active_account(&mut self) -> Result<Account, Self::Error>;
    fn check_target(&mut self, account: &Account) -> Result<(), Self::Error>;
    fn check_password(&mut self, password: &[u8]) -> Result<(), Self::Error>;
}

pub enum PasswordBindError<E> {
    Catalog(E),
    InvalidLimit(LimitKind),
    EmptyName,
    DuplicateTls(TlsField),
}

pub struct PasswordChange {
    pub account: Account,
    pub password: Box<[u8]>,
    pub tls: TlsPolicy,
    pub limits: ConnectionLimits,
    pub current_account_only: bool,
}

pub enum PasswordWriteResult<E> {
    Applied,
    EncodingError(E),
    ServiceError(E),
}

pub trait PasswordService {
    type Error;

    fn write(&mut self, change: &PasswordChange) -> PasswordWriteResult<Self::Error>;
    fn clear_expiration_for_session(&mut self, username: &[u8]);
}

impl PasswordChange {
    pub fn bind<C: PasswordCatalog>(
        statement: &Node,
        capability: &mut C,
    ) -> Result<Option<Self>, PasswordBindError<C::Error>> {
        use PasswordBindError::*;

        let Some(syntax) = statement.password_change() else {
            return Ok(None);
        };
        let limits = ConnectionLimits::bind(&syntax.limits).map_err(InvalidLimit)?;
        let modifies_limits =
            limits.connections_per_hour.is_some() || limits.user_connections.is_some();
        let modifies_tls = syntax.tls.mode != TlsMode::Absent;
        let account = capability.normalize(syntax.account).map_err(Catalog)?;
        if !syntax.current && account.name.is_empty() {
            return Err(EmptyName);
        }
        let current_account = capability.active_account().map_err(Catalog)?;
        let current_account_only = !modifies_limits
            && !modifies_tls
            && account.name == current_account.name
            && account.host == current_account.host;
        capability.check_target(&account).map_err(Catalog)?;
        let password = if modifies_limits || modifies_tls {
            Box::default()
        } else {
            capability
                .check_password(syntax.password)
                .map_err(Catalog)?;
            syntax.password.into()
        };
        let tls = TlsPolicy::bind(syntax.tls).map_err(DuplicateTls)?;
        Ok(Some(Self {
            account,
            password,
            tls,
            limits,
            current_account_only,
        }))
    }

    pub fn execute<S: PasswordService>(&self, service: &mut S) -> Result<(), S::Error> {
        match service.write(self) {
            PasswordWriteResult::Applied => {
                service.clear_expiration_for_session(&self.account.name);
                Ok(())
            }
            PasswordWriteResult::EncodingError(error) => {
                service.clear_expiration_for_session(&self.account.name);
                Err(error)
            }
            PasswordWriteResult::ServiceError(error) => Err(error),
        }
    }
}
