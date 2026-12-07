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
use crate::role_activation::{AccountLookup, RoleAccount};
use sql_parser::{Node, RoleMembershipSyntax};

pub trait MembershipCatalog {
    type Error;

    fn member_names(&mut self, nodes: &[Node]) -> Result<Vec<Account>, Self::Error>;
    fn grant_member(&mut self, name: &Account) -> Result<Option<u64>, Self::Error>;
    fn revoke_member(&mut self, name: &Account) -> Result<Option<u64>, Self::Error>;
    fn role(&mut self, spec: &Node) -> Result<AccountLookup<RoleAccount>, Self::Error>;
    fn revoke_role_limit(&self) -> usize;
    fn require_sql_context(&mut self) -> Result<(), Self::Error>;
    fn authorize(&mut self, roles: &[u64]) -> Result<(), Self::Error>;
}

pub enum MembershipError<E> {
    Catalog(E),
    UnknownAccount(Account),
    Circular { role: Account, member: Account },
    EmptyRoles,
    RoleListFull,
}

pub enum MembershipChange {
    Grant {
        roles: Vec<Account>,
        members: Vec<Account>,
        admin_option: bool,
    },
    Revoke {
        roles: Vec<u64>,
        members: Vec<u64>,
    },
    WarnUnknown(Account),
}

pub trait MembershipService {
    type Error;

    fn grant_roles(
        &mut self,
        roles: &[Account],
        members: &[Account],
        admin_option: bool,
    ) -> Result<(), Self::Error>;
    fn revoke_roles(&mut self, roles: &[u64], member: u64) -> Result<(), Self::Error>;
}

impl MembershipChange {
    pub fn bind<C: MembershipCatalog>(
        statement: &Node,
        catalog: &mut C,
    ) -> Result<Option<Self>, MembershipError<C::Error>> {
        match statement.role_membership() {
            Some(RoleMembershipSyntax::Grant {
                roles,
                members,
                admin_option,
            }) => Self::bind_grant(roles, members, admin_option, catalog).map(Some),
            Some(RoleMembershipSyntax::Revoke {
                roles,
                members,
                if_exists,
                ignore_unknown_user,
            }) => {
                Self::bind_revoke(roles, members, if_exists, ignore_unknown_user, catalog).map(Some)
            }
            None => Ok(None),
        }
    }

    fn bind_grant<C: MembershipCatalog>(
        roles: &[Node],
        members: &[Node],
        admin_option: bool,
        catalog: &mut C,
    ) -> Result<Self, MembershipError<C::Error>> {
        use MembershipError::*;

        let names = catalog.member_names(members).map_err(Catalog)?;
        let mut member_ids = Vec::new();
        let mut unique_members = Vec::new();
        for name in &names {
            let Some(id) = catalog.grant_member(name).map_err(Catalog)? else {
                return Err(UnknownAccount(name.clone()));
            };
            if !member_ids.contains(&id) {
                member_ids.push(id);
                unique_members.push(name.clone());
            }
        }
        catalog.require_sql_context().map_err(Catalog)?;
        let mut role_ids = Vec::new();
        let mut unique_roles = Vec::new();
        for spec in roles {
            let role = match catalog.role(spec).map_err(Catalog)? {
                AccountLookup::Found(role) => role,
                AccountLookup::Empty(account) | AccountLookup::Missing(account) => {
                    return Err(UnknownAccount(account));
                }
            };
            if let Some(member) = names
                .iter()
                .find(|member| member.name == role.account.name && member.host == role.account.host)
            {
                return Err(Circular {
                    role: role.account,
                    member: member.clone(),
                });
            }
            if !role_ids.contains(&role.id) {
                role_ids.push(role.id);
                unique_roles.push(role.account);
            }
        }
        catalog.authorize(&role_ids).map_err(Catalog)?;
        Ok(Self::Grant {
            roles: unique_roles,
            members: unique_members,
            admin_option,
        })
    }

    fn bind_revoke<C: MembershipCatalog>(
        roles: &[Node],
        members: &[Node],
        if_exists: bool,
        ignore_unknown_user: bool,
        catalog: &mut C,
    ) -> Result<Self, MembershipError<C::Error>> {
        use MembershipError::*;

        let mut role_ids = Vec::new();
        for spec in roles {
            match catalog.role(spec).map_err(Catalog)? {
                AccountLookup::Found(role) => {
                    if !role_ids.contains(&role.id) {
                        if role_ids.len() == catalog.revoke_role_limit() {
                            return Err(RoleListFull);
                        }
                        role_ids.push(role.id);
                    }
                }
                AccountLookup::Empty(name) | AccountLookup::Missing(name) => {
                    return if if_exists {
                        Ok(Self::WarnUnknown(name))
                    } else {
                        Err(UnknownAccount(name))
                    };
                }
            }
        }
        catalog.authorize(&role_ids).map_err(Catalog)?;
        let names = catalog.member_names(members).map_err(Catalog)?;
        let mut member_ids = Vec::new();
        for name in names {
            match catalog.revoke_member(&name).map_err(Catalog)? {
                Some(id) => member_ids.push(id),
                None if ignore_unknown_user => return Ok(Self::WarnUnknown(name)),
                None => return Err(UnknownAccount(name)),
            }
        }
        if role_ids.is_empty() {
            return Err(EmptyRoles);
        }
        Ok(Self::Revoke {
            roles: role_ids,
            members: member_ids,
        })
    }

    pub fn execute<S: MembershipService>(&self, service: &mut S) -> Result<(), S::Error> {
        match self {
            Self::Grant {
                roles,
                members,
                admin_option,
            } => service.grant_roles(roles, members, *admin_option),
            Self::Revoke { roles, members } => {
                for member in members {
                    service.revoke_roles(roles, *member)?;
                }
                Ok(())
            }
            Self::WarnUnknown(_) => Ok(()),
        }
    }
}
