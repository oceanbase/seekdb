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

//! Object-specific ACL columns and PostgreSQL initial privileges.

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AclKind {
    Table,
    Sequence,
    LargeObject,
    Language,
    Database,
    Schema,
    Function,
    Type,
}

impl AclKind {
    pub fn modes(self) -> Privileges {
        match self {
            Self::Table => Privileges::TABLE,
            Self::Sequence => Privileges::SEQUENCE,
            Self::LargeObject => Privileges::SELECT.union(Privileges::UPDATE),
            Self::Database => Privileges::DATABASE,
            Self::Schema => Privileges::SCHEMA,
            Self::Function => Privileges::EXECUTE,
            Self::Type | Self::Language => Privileges::USAGE,
        }
    }

    pub(super) fn public(self) -> Privileges {
        match self {
            Self::Database => Privileges::TEMPORARY.union(Privileges::CONNECT),
            Self::Function => Privileges::EXECUTE,
            Self::Type | Self::Language => Privileges::USAGE,
            _ => Privileges::default(),
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Table => "table",
            Self::Sequence => "sequence",
            Self::LargeObject => "large object",
            Self::Database => "database",
            Self::Schema => "schema",
            Self::Function => "function",
            Self::Type => "type",
            Self::Language => "language",
        }
    }

    pub(super) fn validate(self, modes: Privileges) -> Result<(), Error> {
        Self::validate_for(self.name(), self.modes(), modes)
    }

    pub(super) fn validate_for(kind: &'static str, all: Privileges, modes: Privileges) -> Result<(), Error> {
        let invalid = modes.without(all);
        if !invalid.is_empty() {
            for name in [
                "INSERT",
                "SELECT",
                "UPDATE",
                "DELETE",
                "TRUNCATE",
                "REFERENCES",
                "TRIGGER",
                "EXECUTE",
                "USAGE",
                "CREATE",
                "TEMPORARY",
                "CONNECT",
                "MAINTAIN",
            ] {
                if invalid.contains(Privileges::from_name(name).ok_or(Error::InvalidCatalog)?) {
                    return Err(Error::InvalidRelationPrivilege(name, kind));
                }
            }
            return Err(Error::InvalidCatalog);
        }
        Ok(())
    }
}

pub(crate) trait AclRecord: Record<Key = Oid> + Eq {
    fn acl_address(&self) -> ObjectAddress {
        let class = if Self::DEF.oid == LargeObjectMetadata::DEF.oid { LargeObject::DEF.oid } else { Self::DEF.oid };
        ObjectAddress::whole(class, self.key())
    }
    fn acl_owner(&self) -> Oid;
    fn acl(&self) -> Option<&str>;
    fn set_acl(&mut self, value: String);
    fn kind(&self) -> Result<AclKind, Error>;
    fn public_rights(&self) -> Result<Privileges, Error> {
        Ok(self.kind()?.public())
    }
}

macro_rules! acl_record {
    ($ty:ident, $owner:ident, $field:ident, $row:ident => $kind:expr $(, $public:expr)?) => {
        impl AclRecord for $ty {
            fn acl_owner(&self) -> Oid { self.$owner }
            fn acl(&self) -> Option<&str> { self.$field.as_deref() }
            fn set_acl(&mut self, value: String) { self.$field = Some(value); }
            fn kind(&self) -> Result<AclKind, Error> {
                let $row = self;
                $kind
            }
            $(fn public_rights(&self) -> Result<Privileges, Error> {
                let $row = self;
                Ok($public)
            })?
        }
    }
}

acl_record!(Class, relowner, relacl, row => Ok(if row.relkind == "S" { AclKind::Sequence } else { AclKind::Table }));
acl_record!(Language, lanowner, lanacl, _lang => Ok(AclKind::Language),
    if _lang.lanpltrusted != 0 { Privileges::USAGE } else { Privileges::default() });
acl_record!(LargeObjectMetadata, lomowner, lomacl, _row => Ok(AclKind::LargeObject));
acl_record!(Database, datdba, datacl, _row => Ok(AclKind::Database));
acl_record!(Namespace, nspowner, nspacl, _ns => Ok(AclKind::Schema),
match _ns.oid {
    // Fresh clusters permit creation in public. Explicit grants or
    // revocations replace that initial policy, including after restart.
    Oid(2200) => Privileges::SCHEMA,
    Oid(11) | Oid(13207) => Privileges::USAGE,
    _ => Privileges::default(),
});
acl_record!(Proc, proowner, proacl, _row => Ok(AclKind::Function));
acl_record!(TypeDefinition, typowner, typacl, _row => Ok(AclKind::Type));
acl_record!(DefaultAcl, defaclrole, defaclacl, row => AclKind::from_code(&row.defaclobjtype));
