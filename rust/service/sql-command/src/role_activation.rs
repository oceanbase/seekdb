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
use sql_parser::{Node, RoleSelection};

pub struct RoleAccount {
    pub id: u64,
    pub account: Account,
}

pub struct MemberRoles {
    pub member: RoleAccount,
    pub granted: Vec<u64>,
}

pub enum AccountLookup<T> {
    Found(T),
    Missing(Account),
    Empty(Account),
}

pub trait RoleCatalog {
    type Error;

    fn actor(&self) -> u64;
    fn session_member(&mut self) -> Result<MemberRoles, Self::Error>;
    fn default_member(
        &mut self,
        spec: &Node,
        alter_user: bool,
    ) -> Result<AccountLookup<MemberRoles>, Self::Error>;
    fn role(&mut self, spec: &Node) -> Result<AccountLookup<RoleAccount>, Self::Error>;
    fn check_default_role_privilege(&mut self, external: bool) -> Result<(), Self::Error>;
}

pub enum RoleActivationError<E> {
    Catalog(E),
    UnknownAccount(Account),
    MissingMember(Account),
    MissingRole(Account),
    MissingSessionRole(Account),
    RoleNotGranted { role: Account, member: Account },
}

pub enum ActivationScope {
    Session,
    Default(Vec<u64>),
}

pub struct RoleActivation {
    pub scope: ActivationScope,
    pub selection: RoleSelection,
    pub roles: Vec<u64>,
}

pub struct SessionRole {
    pub id: u64,
    pub default_enabled: bool,
}

pub trait RoleActivationService {
    type Error;

    fn session_roles(&mut self) -> Result<Vec<SessionRole>, Self::Error>;
    fn set_session_roles(&mut self, roles: &[u64]) -> Result<(), Self::Error>;
    fn set_default_roles(
        &mut self,
        members: &[u64],
        selection: RoleSelection,
        roles: &[u64],
    ) -> Result<(), Self::Error>;
}

impl RoleActivation {
    pub fn bind<C: RoleCatalog>(
        statement: &Node,
        catalog: &mut C,
    ) -> Result<Option<Self>, RoleActivationError<C::Error>> {
        use RoleActivationError::*;

        let Some(syntax) = statement.role_activation() else {
            return Ok(None);
        };
        let mut members = Vec::new();
        if syntax.session_only {
            members.push(catalog.session_member().map_err(Catalog)?);
        } else {
            for spec in syntax.accounts {
                let member = match catalog
                    .default_member(spec, syntax.alter_user)
                    .map_err(Catalog)?
                {
                    AccountLookup::Found(member) => member,
                    AccountLookup::Missing(name) => return Err(UnknownAccount(name)),
                    AccountLookup::Empty(name) if syntax.alter_user => {
                        return Err(MissingMember(name))
                    }
                    AccountLookup::Empty(name) => return Err(UnknownAccount(name)),
                };
                members.push(member);
            }
        }
        let except = syntax.selection == RoleSelection::AllExcept;
        let mut roles = Vec::new();
        for spec in syntax.roles {
            let role = match catalog.role(spec).map_err(Catalog)? {
                AccountLookup::Found(role) => role,
                AccountLookup::Missing(_) if except => continue,
                AccountLookup::Missing(name) => return Err(UnknownAccount(name)),
                AccountLookup::Empty(name) if syntax.session_only => {
                    return Err(MissingSessionRole(name));
                }
                AccountLookup::Empty(name) => return Err(MissingRole(name)),
            };
            if roles.contains(&role.id) {
                continue;
            }
            if let Some(index) = members
                .iter()
                .position(|member| !member.granted.contains(&role.id))
            {
                if !except {
                    return Err(RoleNotGranted {
                        role: role.account,
                        member: members.swap_remove(index).member.account,
                    });
                }
            } else {
                roles.push(role.id);
            }
        }
        let scope = if syntax.session_only {
            ActivationScope::Session
        } else {
            let external = members
                .iter()
                .any(|member| member.member.id != catalog.actor());
            catalog
                .check_default_role_privilege(external)
                .map_err(Catalog)?;
            ActivationScope::Default(members.into_iter().map(|member| member.member.id).collect())
        };
        Ok(Some(Self {
            scope,
            selection: syntax.selection,
            roles,
        }))
    }

    pub fn execute<S: RoleActivationService>(&self, service: &mut S) -> Result<(), S::Error> {
        match &self.scope {
            ActivationScope::Default(members) => {
                service.set_default_roles(members, self.selection, &self.roles)
            }
            ActivationScope::Session => {
                let assigned = service.session_roles()?;
                if self.selection == RoleSelection::Listed {
                    return service.set_session_roles(&self.roles);
                }
                let active: Vec<_> = assigned
                    .into_iter()
                    .filter(|role| match self.selection {
                        RoleSelection::All => true,
                        RoleSelection::AllExcept => !self.roles.contains(&role.id),
                        RoleSelection::Default => role.default_enabled,
                        RoleSelection::None => false,
                        _ => unreachable!("validated role selection"),
                    })
                    .map(|role| role.id)
                    .collect();
                service.set_session_roles(&active)
            }
        }
    }
}
