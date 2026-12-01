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
use crate::account_management::{AccountMutationError, AccountWrite};
use sql_parser::{CredentialSyntax, Node, TlsField, TlsMode, TlsRequirement};

pub struct TlsPolicy {
    pub mode: TlsMode,
    pub cipher: Option<Box<[u8]>>,
    pub issuer: Option<Box<[u8]>>,
    pub subject: Option<Box<[u8]>>,
}

impl TlsPolicy {
    pub fn bind(syntax: TlsRequirement<'_>) -> Result<Self, TlsField> {
        let mut tls = Self {
            mode: syntax.mode,
            cipher: None,
            issuer: None,
            subject: None,
        };
        for option in syntax.options {
            let slot = match option.field {
                TlsField::Cipher => &mut tls.cipher,
                TlsField::Issuer => &mut tls.issuer,
                TlsField::Subject => &mut tls.subject,
                _ => unreachable!("validated TLS option"),
            };
            if slot.is_some() {
                return Err(option.field);
            }
            *slot = Some(option.value.into());
        }
        Ok(tls)
    }
}

pub enum LimitKind {
    ConnectionsPerHour,
    UserConnections,
}

pub struct ConnectionLimits {
    pub connections_per_hour: Option<u32>,
    pub user_connections: Option<u32>,
}

impl ConnectionLimits {
    pub fn bind(syntax: &sql_parser::AccountLimits<'_>) -> Result<Self, LimitKind> {
        let limit = |nodes: &[Node], kind| {
            nodes
                .first()
                .map(|node| {
                    node.account_limit()
                        .map(|value| u32::try_from(value).unwrap_or(u32::MAX))
                        .ok_or(kind)
                })
                .transpose()
        };
        Ok(Self {
            connections_per_hour: limit(
                syntax.connections_per_hour,
                LimitKind::ConnectionsPerHour,
            )?,
            user_connections: limit(syntax.user_connections, LimitKind::UserConnections)?,
        })
    }
}

pub(crate) fn is_encoded_password(text: &[u8]) -> bool {
    text.len() == 41 && text[0] == b'*' && text[1..].iter().all(u8::is_ascii_hexdigit)
}

pub enum Credential {
    Absent,
    Plaintext(Box<[u8]>),
    Encoded(Box<[u8]>),
}

pub struct NewUser {
    pub account: Account,
    pub credential: Credential,
}

pub trait UserIdentityService {
    type Error;

    fn resolve(&mut self, account: &Node) -> Result<Account, Self::Error>;
    fn check_password(&mut self, password: &[u8]) -> Result<(), Self::Error>;
}

pub enum UserCreationError<E> {
    Service(E),
    InvalidLimit(LimitKind),
    EmptyName(Box<[u8]>),
    InvalidHash,
    LongName(Box<[u8]>),
    DuplicateTls(TlsField),
}

pub struct UserCreation {
    pub accounts: Vec<NewUser>,
    pub limits: ConnectionLimits,
    pub tls: TlsPolicy,
    pub if_not_exists: bool,
}

pub trait UserCreationService {
    type Error;

    fn create(&mut self, command: &UserCreation) -> Result<AccountWrite<Self::Error>, Self::Error>;
}

impl UserCreation {
    pub fn bind<C: UserIdentityService>(
        node: &Node,
        capability: &mut C,
        max_name_len: usize,
    ) -> Result<Option<Self>, UserCreationError<C::Error>> {
        use UserCreationError::*;

        let Some(syntax) = node.create_user() else {
            return Ok(None);
        };
        let limits = ConnectionLimits::bind(&syntax.limits).map_err(InvalidLimit)?;
        let mut accounts = Vec::new();
        for item in syntax.accounts() {
            let account = capability.resolve(item.account).map_err(Service)?;
            if account.name.is_empty() {
                return Err(EmptyName(account.host));
            }
            let credential = match item.credential {
                CredentialSyntax::Absent => {
                    capability.check_password(&[]).map_err(Service)?;
                    Credential::Absent
                }
                CredentialSyntax::Plaintext(text) => {
                    capability.check_password(text).map_err(Service)?;
                    Credential::Plaintext(text.into())
                }
                CredentialSyntax::Encoded(text) => {
                    if !is_encoded_password(text) {
                        return Err(InvalidHash);
                    }
                    Credential::Encoded(text.into())
                }
            };
            if account.name.len() > max_name_len {
                return Err(LongName(account.name));
            }
            accounts.push(NewUser {
                account,
                credential,
            });
        }
        let tls = TlsPolicy::bind(syntax.tls).map_err(DuplicateTls)?;
        Ok(Some(Self {
            accounts,
            limits,
            tls,
            if_not_exists: syntax.if_not_exists,
        }))
    }

    pub fn execute<S: UserCreationService>(
        &self,
        service: &mut S,
    ) -> Result<(), AccountMutationError<S::Error>> {
        use AccountMutationError::*;

        let written = service.create(self).map_err(Service)?;
        written.outcome.map_err(Service)?;
        if written.failed.is_empty() {
            return Ok(());
        }
        let mut message = Vec::new();
        for index in written.failed {
            let user = usize::try_from(index)
                .ok()
                .and_then(|index| self.accounts.get(index))
                .ok_or(InvalidFailureIndex)?;
            append_account(&mut message, &user.account);
        }
        Err(Failed(message))
    }
}
