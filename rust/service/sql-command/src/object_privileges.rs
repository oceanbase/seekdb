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
use crate::user_creation::{is_encoded_password, Credential, NewUser};
use sql_parser::{
    CredentialSyntax, Node, Privilege, PrivilegeChangeSyntax, PrivilegeMutation, PrivilegeObject,
    PrivilegeScope,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Global,
    Database,
    Table,
    Routine,
}

#[derive(Clone, Copy)]
pub enum Object {
    Invalid,
    Wildcard,
    Table,
    Index,
    Procedure,
    Function,
}

pub struct Names {
    pub database: Box<[u8]>,
    pub object: Box<[u8]>,
}

pub struct ObjectFact {
    pub kind: Object,
    pub id: Option<u64>,
}

pub struct Target {
    pub scope: Scope,
    pub names: Names,
    pub object: ObjectFact,
}

pub struct ColumnPrivilege {
    pub name: Box<[u8]>,
    pub privilege: Privilege,
}

pub struct PrivilegeSet {
    pub privileges: Vec<Privilege>,
    pub columns: Vec<ColumnPrivilege>,
}

pub struct RevocableMember {
    pub id: u64,
    pub root: bool,
}

pub trait PrivilegeCatalog {
    type Error;

    fn actor_name(&self) -> &[u8];
    fn may_create_implicitly(&self) -> bool;
    fn allow_missing_table(&self) -> bool;
    fn select_names(
        &mut self,
        scope: Scope,
        database: Option<&[u8]>,
        object: &[u8],
    ) -> Result<Names, Self::Error>;
    fn normalize_names(&mut self, names: &Names) -> Result<Names, Self::Error>;
    fn resolve_object(
        &mut self,
        kind: PrivilegeObject,
        names: &Names,
        granting: bool,
    ) -> Result<ObjectFact, Self::Error>;
    fn table_exists(&mut self, names: &Names) -> Result<bool, Self::Error>;
    fn grant_member(&mut self, spec: &Node) -> Result<Account, Self::Error>;
    fn revoke_member(&mut self, spec: &Node) -> Result<Account, Self::Error>;
    fn check_password(&mut self, password: &[u8]) -> Result<(), Self::Error>;
    fn check_grant_account(&mut self, request: &Account) -> Result<(), Self::Error>;
    fn check_revoke_account(&mut self, id: u64) -> Result<(), Self::Error>;
    fn check_revoke_all_privilege(&mut self) -> Result<(), Self::Error>;
    fn find_revoke_member(
        &mut self,
        account: &Account,
    ) -> Result<Option<RevocableMember>, Self::Error>;
}

pub enum PrivilegeBindError<E> {
    Catalog(E),
    QualifiedWildcard,
    InvalidPrivilege,
    DbScope,
    ObjectScope,
    MissingTable(Names),
    LongName(Box<[u8]>),
    EmptyName(Box<[u8]>),
    InvalidHash,
    UnknownRevokeMember(Account),
    RevokeRootGlobally,
}

pub enum Action {
    Grant {
        members: Vec<NewUser>,
        may_create_implicitly: bool,
        requires_create_user: bool,
    },
    Revoke {
        members: Vec<u64>,
        all: bool,
        missing: Option<Account>,
    },
}

pub struct PrivilegeChange {
    pub target: Target,
    pub selection: PrivilegeSet,
    pub action: Action,
}

pub trait PrivilegeService {
    type Error;
    type Revoker;

    fn grant(
        &mut self,
        target: &Target,
        privileges: &PrivilegeSet,
        members: &[NewUser],
        may_create_implicitly: bool,
    ) -> Result<(), Self::Error>;
    fn prepare_revoke(&mut self, target: &Target) -> Result<Self::Revoker, Self::Error>;
    fn revoke(
        &mut self,
        revoker: &Self::Revoker,
        target: &Target,
        privileges: &PrivilegeSet,
        all: bool,
        member: u64,
    ) -> Result<(), Self::Error>;
}

fn privilege_applies(privilege: Privilege, scope: Scope) -> bool {
    matches!(
        (scope, privilege),
        (Scope::Global, _)
            | (
                _,
                Privilege::All | Privilege::GrantOption | Privilege::Usage
            )
            | (
                Scope::Table | Scope::Database,
                Privilege::Alter
                    | Privilege::Create
                    | Privilege::Delete
                    | Privilege::Drop
                    | Privilege::Insert
                    | Privilege::Update
                    | Privilege::Select
                    | Privilege::Index
                    | Privilege::CreateView
                    | Privilege::ShowView
                    | Privilege::References
                    | Privilege::Trigger,
            )
            | (
                Scope::Database,
                Privilege::CreateRoutine | Privilege::LockTables
            )
            | (
                Scope::Database | Scope::Routine,
                Privilege::AlterRoutine | Privilege::Execute
            )
    )
}

fn bind_target<C: PrivilegeCatalog>(
    syntax: &PrivilegeChangeSyntax<'_>,
    catalog: &mut C,
) -> Result<Target, PrivilegeBindError<C::Error>> {
    use PrivilegeBindError::*;

    let Some(target) = &syntax.target else {
        catalog.check_revoke_all_privilege().map_err(Catalog)?;
        return Ok(Target {
            scope: Scope::Global,
            names: Names {
                database: Box::default(),
                object: Box::default(),
            },
            object: ObjectFact {
                kind: Object::Invalid,
                id: None,
            },
        });
    };
    let routine = matches!(
        target.object,
        PrivilegeObject::Procedure | PrivilegeObject::Function
    );
    let scope = match target.scope {
        PrivilegeScope::Global => Scope::Global,
        PrivilegeScope::Database => Scope::Database,
        PrivilegeScope::Object if routine => Scope::Routine,
        PrivilegeScope::Object => Scope::Table,
        _ => return Err(QualifiedWildcard),
    };
    let names = catalog
        .select_names(scope, target.database, target.name)
        .map_err(Catalog)?;
    if routine && scope != Scope::Routine {
        return Err(ObjectScope);
    }
    let names = catalog.normalize_names(&names).map_err(Catalog)?;
    let object = catalog
        .resolve_object(
            target.object,
            &names,
            matches!(syntax.mutation, PrivilegeMutation::Grant),
        )
        .map_err(Catalog)?;
    Ok(Target {
        scope,
        names,
        object,
    })
}

fn bind_selection<E>(
    scope: Scope,
    syntax: &PrivilegeChangeSyntax<'_>,
) -> Result<PrivilegeSet, PrivilegeBindError<E>> {
    use PrivilegeBindError::*;

    let mut privileges = Vec::new();
    let mut columns = Vec::new();
    for entry in syntax.privileges() {
        let privilege = entry.privilege.ok_or(InvalidPrivilege)?;
        if !privilege_applies(privilege, scope) {
            return Err(if scope == Scope::Database {
                DbScope
            } else {
                ObjectScope
            });
        }
        let mut names = entry.columns().peekable();
        if scope == Scope::Table && names.peek().is_some() {
            columns.extend(names.map(|name| ColumnPrivilege {
                name: name.into(),
                privilege,
            }));
        } else if !privileges.contains(&privilege) {
            privileges.push(privilege);
        }
    }
    if syntax.grant_option && !privileges.contains(&Privilege::GrantOption) {
        privileges.push(Privilege::GrantOption);
    }
    Ok(PrivilegeSet {
        privileges,
        columns,
    })
}

fn bind_grant<C: PrivilegeCatalog>(
    syntax: &PrivilegeChangeSyntax<'_>,
    catalog: &mut C,
    max_name_len: usize,
) -> Result<Action, PrivilegeBindError<C::Error>> {
    use PrivilegeBindError::*;

    let may_create_implicitly = catalog.may_create_implicitly();
    let mut members = Vec::new();
    let mut requires_create_user = false;
    for input in syntax.accounts() {
        let account = catalog.grant_member(input.account).map_err(Catalog)?;
        let credential = match input.credential {
            CredentialSyntax::Absent => Credential::Absent,
            CredentialSyntax::Encoded(text) if !is_encoded_password(text) => {
                return Err(InvalidHash)
            }
            CredentialSyntax::Encoded(text) => Credential::Encoded(text.into()),
            CredentialSyntax::Plaintext(text) => {
                catalog.check_password(text).map_err(Catalog)?;
                Credential::Plaintext(text.into())
            }
        };
        if !matches!(credential, Credential::Absent)
            && account.name.as_ref() != catalog.actor_name()
        {
            requires_create_user = true;
        }
        if account.name.len() > max_name_len {
            return Err(LongName(account.name));
        }
        if account.name.is_empty() {
            return Err(EmptyName(account.host));
        }
        catalog.check_grant_account(&account).map_err(Catalog)?;
        members.push(NewUser {
            account,
            credential,
        });
    }
    Ok(Action::Grant {
        members,
        may_create_implicitly,
        requires_create_user,
    })
}

fn bind_revoke<C: PrivilegeCatalog>(
    syntax: &PrivilegeChangeSyntax<'_>,
    catalog: &mut C,
    scope: Scope,
    max_name_len: usize,
) -> Result<Action, PrivilegeBindError<C::Error>> {
    use PrivilegeBindError::*;

    let all = matches!(syntax.mutation, PrivilegeMutation::RevokeAll);
    let mut members = Vec::new();
    let mut missing = None;
    for input in syntax.accounts() {
        let account = catalog.revoke_member(input.account).map_err(Catalog)?;
        if account.name.len() > max_name_len {
            return Err(LongName(account.name));
        }
        let Some(member) = catalog.find_revoke_member(&account).map_err(Catalog)? else {
            if !syntax.ignore_unknown_user {
                return Err(UnknownRevokeMember(account));
            }
            missing = Some(account);
            break;
        };
        if member.root && scope == Scope::Global {
            return Err(RevokeRootGlobally);
        }
        catalog.check_revoke_account(member.id).map_err(Catalog)?;
        members.push(member.id);
    }
    Ok(Action::Revoke {
        members,
        all,
        missing,
    })
}

impl PrivilegeChange {
    pub fn bind<C: PrivilegeCatalog>(
        node: &Node,
        catalog: &mut C,
        max_name_len: usize,
    ) -> Result<Option<Self>, PrivilegeBindError<C::Error>> {
        use PrivilegeBindError::*;

        let Some(syntax) = node.privilege_change() else {
            return Ok(None);
        };
        let target = bind_target(&syntax, catalog)?;
        let selection = bind_selection(target.scope, &syntax)?;
        let action = if matches!(syntax.mutation, PrivilegeMutation::Grant) {
            if target.scope == Scope::Table
                && !catalog.table_exists(&target.names).map_err(Catalog)?
                && !selection
                    .privileges
                    .iter()
                    .any(|p| matches!(*p, Privilege::All | Privilege::Create))
                && !catalog.allow_missing_table()
            {
                return Err(MissingTable(target.names));
            }
            bind_grant(&syntax, catalog, max_name_len)?
        } else {
            bind_revoke(&syntax, catalog, target.scope, max_name_len)?
        };
        Ok(Some(Self {
            target,
            selection,
            action,
        }))
    }

    pub fn execute<S: PrivilegeService>(&self, service: &mut S) -> Result<(), S::Error> {
        match &self.action {
            Action::Grant {
                members,
                may_create_implicitly,
                ..
            } => service.grant(
                &self.target,
                &self.selection,
                members,
                *may_create_implicitly,
            ),
            Action::Revoke {
                missing: Some(_), ..
            } => Ok(()),
            Action::Revoke { members, all, .. } => {
                let revoker = service.prepare_revoke(&self.target)?;
                for member in members {
                    service.revoke(&revoker, &self.target, &self.selection, *all, *member)?;
                }
                Ok(())
            }
        }
    }
}
