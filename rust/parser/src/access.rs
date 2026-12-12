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

use crate::ast::{
    AccessOptions, AccountIdentity, AccountKind, AccountLimits, AccountNameForm, AuthenticationKind,
    Privilege, PrivilegeObject, PrivilegeScope, PrivilegeTarget, RoleSelection, TlsMode, TlsField, TlsOption, TlsRequirement,
};
use crate::node::{Kind, Node};

fn child(node: &Node, kind: Kind) -> Option<&Node> {
    node.children.iter().find(|child| child.kind == kind)
}

fn list(node: &Node, kind: Kind) -> &[Node] {
    child(node, kind).map_or(&[], |list| list.children.as_slice())
}

fn role_selection(statement: &Node) -> Option<&Node> {
    statement.children.iter().find(|child| {
        matches!(
            child.kind,
            Kind::ListedRoles
                | Kind::AllRoles
                | Kind::AllExceptRoles
                | Kind::NoRoles
                | Kind::DefaultRoles
        )
    })
}

pub(crate) fn access_options(statement: &Node) -> AccessOptions {
    AccessOptions {
        if_exists: child(statement, Kind::IfExists).is_some(),
        if_not_exists: child(statement, Kind::IfNotExists).is_some(),
        grant_option: child(statement, Kind::WithGrantOption).is_some(),
        admin_option: child(statement, Kind::WithAdminOption).is_some(),
        ignore_unknown_user: child(statement, Kind::IgnoreUnknownUser).is_some(),
    }
}

pub(crate) fn account_limits(statement: &Node) -> AccountLimits<'_> {
    let mut limits = AccountLimits { connections_per_hour: &[], user_connections: &[] };
    for option in &statement.children {
        match option.kind {
            Kind::MaxConnectionsPerHour => {
                limits.connections_per_hour = &option.children;
            }
            Kind::MaxUserConnections => {
                limits.user_connections = &option.children;
            }
            _ => {}
        }
    }
    limits
}

pub(crate) fn account_tls(statement: &Node) -> TlsRequirement<'_> {
    let requirement = statement.children.iter().find(|node|
        matches!(node.kind, Kind::TlsNone | Kind::TlsSsl | Kind::TlsX509 | Kind::TlsOptions));
    TlsRequirement {
        mode: match requirement.map(|node| node.kind) {
            Some(Kind::TlsNone) => TlsMode::None,
            Some(Kind::TlsSsl) => TlsMode::Ssl,
            Some(Kind::TlsX509) => TlsMode::X509,
            Some(Kind::TlsOptions) => TlsMode::Specified,
            None => TlsMode::Absent,
            _ => unreachable!(),
        },
        options: requirement.into_iter().flat_map(|node| &node.children).map(|option| TlsOption {
            field: match option.kind {
                Kind::TlsCipher => TlsField::Cipher,
                Kind::TlsIssuer => TlsField::Issuer,
                Kind::TlsSubject => TlsField::Subject,
                _ => unreachable!(),
            },
            value: option.text.as_bytes(),
        }).collect(),
    }
}

pub(crate) fn access_accounts(statement: &Node) -> &[Node] {
    list(statement, Kind::Users)
}

#[derive(Clone, Copy)]
pub enum AccountPrincipal<'a> {
    Current,
    Named {
        name: &'a [u8],
        host: Option<&'a [u8]>,
    },
}

fn account_principal(node: &Node) -> AccountPrincipal<'_> {
    match account_kind(node) {
        AccountKind::Current => AccountPrincipal::Current,
        _ => AccountPrincipal::Named {
            name: account_name(node),
            host: account_has_host(node).then(|| account_host(node)),
        },
    }
}

pub enum CredentialSyntax<'a> {
    Absent,
    Plaintext(&'a [u8]),
    Encoded(&'a [u8]),
}

impl Privilege {
    fn parse(node: &Node) -> Option<Self> {
        if node.kind != Kind::Privilege {
            return None;
        }
        Some(match privilege_name(node) {
            b"alter" => Self::Alter,
            b"create" => Self::Create,
            b"create user" => Self::CreateUser,
            b"delete" => Self::Delete,
            b"drop" => Self::Drop,
            b"grant option" => Self::GrantOption,
            b"insert" => Self::Insert,
            b"update" => Self::Update,
            b"select" => Self::Select,
            b"index" => Self::Index,
            b"create view" => Self::CreateView,
            b"show view" => Self::ShowView,
            b"show databases" => Self::ShowDatabases,
            b"super" => Self::Super,
            b"process" => Self::Process,
            b"file" => Self::File,
            b"replication slave" => Self::ReplicationSlave,
            b"replication client" => Self::ReplicationClient,
            b"alter system" => Self::AlterSystem,
            b"execute" => Self::Execute,
            b"alter routine" => Self::AlterRoutine,
            b"create routine" => Self::CreateRoutine,
            b"shutdown" => Self::Shutdown,
            b"reload" => Self::Reload,
            b"lock tables" => Self::LockTables,
            b"references" => Self::References,
            b"create role" => Self::CreateRole,
            b"drop role" => Self::DropRole,
            b"trigger" => Self::Trigger,
            b"read" => Self::Read,
            b"write" => Self::Write,
            b"create ai model" => Self::CreateAiModel,
            b"alter ai model" => Self::AlterAiModel,
            b"drop ai model" => Self::DropAiModel,
            b"access ai model" => Self::AccessAiModel,
            b"usage" => Self::Usage,
            b"all" => Self::All,
            _ => return None,
        })
    }
}

pub enum PrivilegeMutation {
    Grant,
    Revoke,
    RevokeAll,
}

pub struct PrivilegeEntry<'a> {
    pub privilege: Option<Privilege>,
    columns: &'a [Node],
}

impl PrivilegeEntry<'_> {
    pub fn columns(&self) -> impl Iterator<Item = &[u8]> {
        self.columns.iter().map(|column| column.text.as_bytes())
    }
}

pub struct PrivilegeTargetSyntax<'a> {
    pub scope: PrivilegeScope,
    pub object: PrivilegeObject,
    pub database: Option<&'a [u8]>,
    pub name: &'a [u8],
}

pub struct PrivilegeChangeSyntax<'a> {
    pub mutation: PrivilegeMutation,
    pub grant_option: bool,
    pub ignore_unknown_user: bool,
    pub target: Option<PrivilegeTargetSyntax<'a>>,
    privileges: &'a [Node],
    accounts: &'a [Node],
}

impl PrivilegeChangeSyntax<'_> {
    pub fn privileges(&self) -> impl Iterator<Item = PrivilegeEntry<'_>> {
        self.privileges.iter().map(|node| PrivilegeEntry {
            privilege: Privilege::parse(node),
            columns: privilege_columns(node),
        })
    }

    pub fn accounts(&self) -> impl Iterator<Item = UserCreationInput<'_>> {
        self.accounts.iter().map(credential_account)
    }
}

impl Node {
    pub fn privilege_change(&self) -> Option<PrivilegeChangeSyntax<'_>> {
        let mutation = match self.kind {
            Kind::Grant => PrivilegeMutation::Grant,
            Kind::Revoke => PrivilegeMutation::Revoke,
            Kind::RevokeAll => PrivilegeMutation::RevokeAll,
            _ => return None,
        };
        let options = access_options(self);
        let target = (!matches!(mutation, PrivilegeMutation::RevokeAll)).then(|| {
            let target = access_target(self);
            PrivilegeTargetSyntax {
                scope: target.scope,
                object: target.object,
                database: target.explicit_database.then(|| access_target_database(self)),
                name: if target.scope == PrivilegeScope::Object { access_target_object(self) } else { &[] },
            }
        });
        Some(PrivilegeChangeSyntax {
            mutation,
            grant_option: options.grant_option,
            ignore_unknown_user: options.ignore_unknown_user,
            target,
            privileges: access_privileges(self),
            accounts: access_accounts(self),
        })
    }
}

pub enum RoleMembershipSyntax<'a> {
    Grant {
        roles: &'a [Node],
        members: &'a [Node],
        admin_option: bool,
    },
    Revoke {
        roles: &'a [Node],
        members: &'a [Node],
        if_exists: bool,
        ignore_unknown_user: bool,
    },
}

impl Node {
    pub fn role_membership(&self) -> Option<RoleMembershipSyntax<'_>> {
        let options = access_options(self);
        let roles = access_roles(self);
        let members = access_accounts(self);
        match self.kind {
            Kind::GrantRole => Some(RoleMembershipSyntax::Grant {
                roles,
                members,
                admin_option: options.admin_option,
            }),
            Kind::RevokeRole => Some(RoleMembershipSyntax::Revoke {
                roles,
                members,
                if_exists: options.if_exists,
                ignore_unknown_user: options.ignore_unknown_user,
            }),
            _ => None,
        }
    }
}

pub struct RoleActivationSyntax<'a> {
    pub session_only: bool,
    pub alter_user: bool,
    pub selection: RoleSelection,
    pub accounts: &'a [Node],
    pub roles: &'a [Node],
}

impl Node {
    pub fn role_activation(&self) -> Option<RoleActivationSyntax<'_>> {
        matches!(
            self.kind,
            Kind::SetRole | Kind::SetDefaultRole | Kind::AlterUserDefaultRole
        )
        .then(|| RoleActivationSyntax {
            session_only: self.kind == Kind::SetRole,
            alter_user: self.kind == Kind::AlterUserDefaultRole,
            selection: access_role_selection(self),
            accounts: access_accounts(self),
            roles: access_roles(self),
        })
    }
}

pub struct PasswordChangeSyntax<'a> {
    pub account: &'a Node,
    pub current: bool,
    pub password: &'a [u8],
    pub limits: AccountLimits<'a>,
    pub tls: TlsRequirement<'a>,
}

impl Node {
    pub fn password_change(&self) -> Option<PasswordChangeSyntax<'_>> {
        if self.kind != Kind::SetPassword {
            return None;
        }
        let account = access_accounts(self).first()?;
        Some(PasswordChangeSyntax {
            account,
            current: account_kind(account) == AccountKind::Current,
            password: account_password(account),
            limits: account_limits(self),
            tls: account_tls(self),
        })
    }
}

pub struct UserCreationInput<'a> {
    pub account: &'a Node,
    pub credential: CredentialSyntax<'a>,
}

pub struct UserCreationSyntax<'a> {
    pub if_not_exists: bool,
    pub limits: AccountLimits<'a>,
    pub tls: TlsRequirement<'a>,
    accounts: &'a [Node],
}

impl UserCreationSyntax<'_> {
    pub fn accounts(&self) -> impl Iterator<Item = UserCreationInput<'_>> {
        self.accounts.iter().map(credential_account)
    }
}

fn credential_account(account: &Node) -> UserCreationInput<'_> {
    UserCreationInput {
        account,
        credential: match account_authentication(account) {
            AuthenticationKind::Absent => CredentialSyntax::Absent,
            AuthenticationKind::Plaintext => CredentialSyntax::Plaintext(account_password(account)),
            AuthenticationKind::Encoded => CredentialSyntax::Encoded(account_password(account)),
        },
    }
}

impl Node {
    pub fn create_user(&self) -> Option<UserCreationSyntax<'_>> {
        (self.kind == Kind::CreateUser).then(|| UserCreationSyntax {
            if_not_exists: access_options(self).if_not_exists,
            limits: account_limits(self),
            tls: account_tls(self),
            accounts: access_accounts(self),
        })
    }

    pub fn account_limit(&self) -> Option<u64> {
        matches!(self.kind, Kind::Int | Kind::Uint).then_some(self.value)
    }
}

pub struct AccountLockSyntax<'a> {
    pub locked: bool,
    accounts: &'a [Node],
}

impl AccountLockSyntax<'_> {
    pub fn accounts(&self) -> impl Iterator<Item = AccountPrincipal<'_>> {
        self.accounts.iter().map(account_principal)
    }
}

impl Node {
    pub fn account_lock(&self) -> Option<AccountLockSyntax<'_>> {
        (self.kind == Kind::LockUser).then(|| AccountLockSyntax {
            locked: self.value != 0,
            accounts: access_accounts(self),
        })
    }
}

pub struct AccountMutationInput<'a> {
    pub principal: AccountPrincipal<'a>,
    pub string_form: bool,
}

pub enum AccountMutationKind {
    CreateRole { if_not_exists: bool },
    Drop { role: bool, if_exists: bool },
    Rename,
}

pub struct AccountMutationSyntax<'a> {
    pub kind: AccountMutationKind,
    /// Rename inputs alternate between source and destination in statement order.
    pub accounts: Vec<AccountMutationInput<'a>>,
}

impl Node {
    /// A single unqualified principal without authentication or resource clauses.
    pub fn simple_role_name(&self) -> Option<&[u8]> {
        let accounts = match self.kind {
            Kind::CreateRole | Kind::DropRole | Kind::CreateUser | Kind::DropUser
                if self.children.iter().all(|item| matches!(item.kind,
                    Kind::Users | Kind::IfExists | Kind::IfNotExists)) => access_accounts(self),
            Kind::SetRole if access_role_selection(self) == RoleSelection::Listed => access_roles(self),
            _ => return None,
        };
        let [account] = accounts else { return None };
        if account.children.len() != 1 || account_kind(account) == AccountKind::Current || account_has_host(account) {
            return None;
        }
        Some(account_name(account))
    }

    pub fn account_mutation(&self) -> Option<AccountMutationSyntax<'_>> {
        let input = |node| AccountMutationInput {
            principal: account_principal(node),
            string_form: account_name_form(node) == AccountNameForm::String,
        };
        let kind = match self.kind {
            Kind::CreateRole => AccountMutationKind::CreateRole {
                if_not_exists: access_options(self).if_not_exists,
            },
            Kind::DropUser | Kind::DropRole => AccountMutationKind::Drop {
                role: self.kind == Kind::DropRole,
                if_exists: access_options(self).if_exists,
            },
            Kind::RenameUser => AccountMutationKind::Rename,
            _ => return None,
        };
        let accounts = match kind {
            AccountMutationKind::Rename => account_renames(self)
                .iter()
                .flat_map(|node| [account_rename_source(node), account_rename_target(node)])
                .map(input)
                .collect(),
            _ => access_accounts(self).iter().map(input).collect(),
        };
        Some(AccountMutationSyntax { kind, accounts })
    }
}

pub(crate) fn account_renames(statement: &Node) -> &[Node] {
    &statement.children
}

pub(crate) fn account_rename_source(rename: &Node) -> &Node {
    &rename.children[0]
}

pub(crate) fn account_rename_target(rename: &Node) -> &Node {
    &rename.children[1]
}

pub(crate) fn access_roles(statement: &Node) -> &[Node] {
    list(role_selection(statement).unwrap_or(statement), Kind::Roles)
}

pub(crate) fn access_privileges(statement: &Node) -> &[Node] {
    list(statement, Kind::Privileges)
}

pub(crate) fn access_role_selection(statement: &Node) -> RoleSelection {
    match role_selection(statement).unwrap().kind {
        Kind::ListedRoles => RoleSelection::Listed,
        Kind::AllRoles => RoleSelection::All,
        Kind::AllExceptRoles => RoleSelection::AllExcept,
        Kind::NoRoles => RoleSelection::None,
        Kind::DefaultRoles => RoleSelection::Default,
        _ => unreachable!(),
    }
}

fn principal(spec: &Node) -> &Node {
    spec.children
        .iter()
        .find(|child| matches!(child.kind, Kind::UserHost | Kind::CurrentUser))
        .unwrap()
}

fn host(spec: &Node) -> Option<&Node> {
    let principal = principal(spec);
    if principal.kind == Kind::CurrentUser || principal.children[1].kind == Kind::Missing {
        None
    } else {
        Some(&principal.children[1])
    }
}

fn authentication(spec: &Node) -> Option<&Node> {
    spec.children.iter().find(|child| {
        matches!(
            child.kind,
            Kind::PlaintextAuthentication | Kind::EncodedAuthentication
        )
    })
}

pub(crate) fn account_identity(principal: &Node) -> AccountIdentity<'_> {
    let name = &principal.children[0];
    let host = &principal.children[1];
    AccountIdentity {
        name: name.text.as_bytes(),
        host: host.text.as_bytes(),
        name_form: if name.kind == Kind::Ident {
            AccountNameForm::Identifier
        } else {
            AccountNameForm::String
        },
        has_host: host.kind != Kind::Missing,
    }
}

pub(crate) fn account_kind(spec: &Node) -> AccountKind {
    if principal(spec).kind == Kind::CurrentUser {
        AccountKind::Current
    } else {
        AccountKind::Named
    }
}

pub(crate) fn account_name_form(spec: &Node) -> AccountNameForm {
    let principal = principal(spec);
    if principal.kind == Kind::CurrentUser || principal.children[0].kind == Kind::Ident {
        AccountNameForm::Identifier
    } else {
        AccountNameForm::String
    }
}

pub(crate) fn account_name(spec: &Node) -> &[u8] {
    let principal = principal(spec);
    if principal.kind == Kind::CurrentUser {
        &[]
    } else {
        principal.children[0].text.as_bytes()
    }
}

pub(crate) fn account_has_host(spec: &Node) -> bool {
    host(spec).is_some()
}

pub(crate) fn account_host(spec: &Node) -> &[u8] {
    host(spec).map_or(&[][..], |host| host.text.as_bytes())
}

pub(crate) fn account_authentication(spec: &Node) -> AuthenticationKind {
    match authentication(spec).map(|auth| auth.kind) {
        None => AuthenticationKind::Absent,
        Some(Kind::PlaintextAuthentication) => AuthenticationKind::Plaintext,
        Some(Kind::EncodedAuthentication) => AuthenticationKind::Encoded,
        _ => unreachable!(),
    }
}

pub(crate) fn account_password(spec: &Node) -> &[u8] {
    authentication(spec).map_or(&[][..], |auth| child(auth, Kind::Password).unwrap().text.as_bytes())
}

pub(crate) fn privilege_name(privilege: &Node) -> &[u8] {
    privilege.text.as_bytes()
}

pub(crate) fn privilege_columns(privilege: &Node) -> &[Node] {
    list(privilege, Kind::ColumnList)
}

pub(crate) fn privilege_target(object: Option<Node>, first: Node, second: Option<Node>) -> Node {
    let (kind, mut children) = if let Some(second) = second {
        let kind = match (first.kind == Kind::Star, second.kind == Kind::Star) {
            (true, true) => Kind::GlobalPrivilegeTarget,
            (false, true) => Kind::DatabasePrivilegeTarget,
            (false, false) => Kind::ObjectPrivilegeTarget,
            (true, false) => Kind::WildcardQualifiedObjectTarget,
        };
        (
            kind,
            vec![
                Node::new(Kind::TargetDatabase, vec![first]),
                Node::new(Kind::TargetObject, vec![second]),
            ],
        )
    } else {
        let kind = if first.kind == Kind::Star {
            Kind::DatabasePrivilegeTarget
        } else {
            Kind::ObjectPrivilegeTarget
        };
        (kind, vec![Node::new(Kind::TargetObject, vec![first])])
    };
    children.extend(object);
    Node::new(kind, children)
}

fn target(statement: &Node) -> &Node {
    statement
        .children
        .iter()
        .find(|child| {
            matches!(
                child.kind,
                Kind::GlobalPrivilegeTarget
                    | Kind::DatabasePrivilegeTarget
                    | Kind::ObjectPrivilegeTarget
                    | Kind::WildcardQualifiedObjectTarget
            )
        })
        .unwrap()
}

pub(crate) fn access_target(statement: &Node) -> PrivilegeTarget {
    let target = target(statement);
    let scope = match target.kind {
        Kind::GlobalPrivilegeTarget => PrivilegeScope::Global,
        Kind::DatabasePrivilegeTarget => PrivilegeScope::Database,
        Kind::ObjectPrivilegeTarget => PrivilegeScope::Object,
        Kind::WildcardQualifiedObjectTarget => PrivilegeScope::WildcardQualifiedObject,
        _ => unreachable!(),
    };
    let object = target
        .children
        .iter()
        .find_map(|child| match child.kind {
            Kind::TablePrivilegeObject => Some(PrivilegeObject::Table),
            Kind::ProcedurePrivilegeObject => Some(PrivilegeObject::Procedure),
            Kind::FunctionPrivilegeObject => Some(PrivilegeObject::Function),
            _ => None,
        })
        .unwrap_or(PrivilegeObject::Unspecified);
    PrivilegeTarget {
        scope,
        object,
        explicit_database: child(target, Kind::TargetDatabase).is_some(),
    }
}

pub(crate) fn access_target_database(statement: &Node) -> &[u8] {
    child(target(statement), Kind::TargetDatabase).map_or(&[][..], |database| database.children[0].text.as_bytes())
}

pub(crate) fn access_target_object(statement: &Node) -> &[u8] {
    child(target(statement), Kind::TargetObject)
        .unwrap()
        .children[0]
        .text.as_bytes()
}
