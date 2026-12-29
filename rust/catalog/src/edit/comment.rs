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

//! Comments belong to object addresses. Column numbers survive renames
//! and cannot move when a different attribute is dropped.
use super::*;

impl ClusterEdit<'_> {
    pub fn comment_role(&self, actor: Oid, name: &str, text: Option<&str>) -> Result<(), Error> {
        let w = self.shared();
        let oid = w.read.role_id(name)?;
        self.lock_role(oid, catalog_storage::ObjectLockMode::ShareUpdateExclusive)?;
        use super::role::MissingRolePrivilege;
        let target = w.read.require::<Role>(oid)?;
        if let Some(missing) = w.read.missing_role_privilege(actor, &target)? {
            let detail = match missing {
                MissingRolePrivilege::Superuser => "The current user must have the SUPERUSER attribute.".into(),
                MissingRolePrivilege::CreateRole => "The current user must have the CREATEROLE attribute.".into(),
                MissingRolePrivilege::Admin => format!(r#"The current user must have the ADMIN option on role "{name}"."#),
            };
            return Err(Error::RoleCommentDenied(detail));
        }
        w.set_role_comment(oid, text)
    }
}

impl Writer<'_> {
    pub(super) fn set_role_comment(self, oid: Oid, text: Option<&str>) -> Result<(), Error> {
        let key = (i64::from(Role::DEF.oid) << 32) | i64::from(oid);
        let old = self.read.get::<SharedDescription>(key)?;
        let new = text.filter(|s| !s.is_empty()).map(|s| SharedDescription {
            _key: key, objoid: oid, classoid: Role::DEF.oid, description: s.into(),
        });
        if old != new { self.change(old.as_ref(), new.as_ref())?; }
        Ok(())
    }
}

pub enum CommentTarget<'a> {
    Table,
    View,
    Sequence,
    Column(&'a str),
    Index,
    Trigger(&'a str),
    Constraint(&'a str),
}

impl CatalogEdit<'_> {
    pub fn comment_schema(&self, name: &str, text: Option<&str>) -> Result<(), Error> {
        let w = self.writer();
        let schema = self.lock_namespace(w.read, name, false)?;
        if !w.read.role_privilege(self.actor, schema.nspowner, "USAGE")? {
            return Err(Error::NotOwner("schema", schema.nspname));
        }
        w.set_comment(ObjectAddress::namespace(schema.oid), text)
    }

    pub fn stage_domain_comment(
        &self, oid: Oid, constraint: Option<&str>, text: Option<&str>,
    ) -> Result<(), Error> {
        let domain = self.owned_scalar_type(oid, true).map_err(|e| match e {
            Error::NotOwner(_, name) => Error::NotOwner("type", name),
            other => other,
        })?;
        let w = self.writer();
        let Some(constraint) = constraint else {
            return w.set_comment(ObjectAddress::row_type(domain.oid), text);
        };
        let row = match self.domain_constraint(&domain, constraint) {
            Err(Error::DomainConstraintNotFound(name, _)) => {
                let label = w.read.resolver().with_search_path(self.path).format_type(oid, None)?;
                return Err(Error::MissingCommentConstraint(name, "domain", label));
            }
            result => result?,
        };
        w.set_comment(ObjectAddress::constraint(row.oid), text)
    }

    pub fn stage_comment(
        &self,
        name: TableName<'_>,
        target: CommentTarget<'_>,
        text: Option<&str>,
    ) -> Result<(), Error> {
        let w = self.writer();
        let kinds: &[&str] = match target {
            CommentTarget::Sequence => &["S"],
            CommentTarget::View => &["v"],
            CommentTarget::Index => &["i", "I"],
            CommentTarget::Trigger(_) | CommentTarget::Column(_) => &["r", "p", "f", "v"],
            CommentTarget::Table | CommentTarget::Constraint(_) => &["r", "p", "f"],
        };
        let class = self.lock_definition(name, kinds, catalog_storage::ObjectLockMode::ShareUpdateExclusive)
            .map_err(|error| match error {
                Error::WrongObjectType if matches!(target, CommentTarget::View) =>
                    Error::WrongRelationKind(name.table.into(), "view"),
                Error::WrongObjectType if matches!(target, CommentTarget::Table) =>
                    Error::WrongRelationKind(name.table.into(), "table"),
                Error::NotOwner(_, name) if matches!(target, CommentTarget::Constraint(_)) =>
                    Error::NotOwner("relation", name),
                other => other,
            })?;
        let address = match target {
            CommentTarget::Column(column) => {
                let attr = w
                    .read
                    .lookup::<Attribute>(Oid(2658), &relation_name_key(class.oid, column))?
                    .filter(|a| a.attisdropped == 0 && a.attnum > 0)
                    .ok_or_else(|| Error::UnknownAttribute(column.into(), class.relname.clone()))?;
                ObjectAddress::column(class.oid, attr.attnum)?
            }
            CommentTarget::Trigger(name) => {
                let trigger = self.find_trigger(&class, name)?
                    .ok_or_else(|| Error::MissingTrigger(name.into(), class.relname.clone()))?;
                ObjectAddress::whole(Trigger::DEF.oid, trigger.oid)
            }
            CommentTarget::Constraint(name) => {
                let row = w
                    .read
                    .children::<Constraint>(Oid(2665), class.oid)?
                    .into_iter()
                    .find(|c| c.conname == name)
                    .ok_or_else(|| Error::MissingCommentConstraint(
                        name.into(), "table", format!(r#""{}""#, class.relname)))?;
                ObjectAddress::constraint(row.oid)
            }
            CommentTarget::Table | CommentTarget::View | CommentTarget::Index | CommentTarget::Sequence => ObjectAddress::relation(class.oid),
        };
        w.set_comment(address, text)
    }
}

impl Writer<'_> {
    pub(super) fn set_comment(self, address: ObjectAddress, text: Option<&str>) -> Result<(), Error> {
        let w = self;
        let old = w.read.get::<Description>(address.description_key())?;
        let new = text.filter(|s| !s.is_empty()).map(|s| Description {
            _key: address.description_key(),
            objoid: address.object_id,
            classoid: address.class_id,
            objsubid: i64::from(address.sub_id),
            description: s.to_string(),
        });
        if old != new {
            w.change(old.as_ref(), new.as_ref())?;
        }
        Ok(())
    }
}

impl ObjectAddress {
    pub(crate) fn description_key(self) -> i64 {
        (i64::from(self.object_id) << 16) | i64::from(self.sub_id)
    }
}

impl Writer<'_> {
    pub(super) fn remove_comments(self, address: ObjectAddress) -> Result<(), Error> {
        if address.sub_id != 0 {
            if let Some(comment) = self.read.get::<Description>(address.description_key())? {
                self.remove(&comment)?;
            }
        } else {
            for comment in self
                .read
                .children::<Description>(Oid(2675), address.object_id)?
            {
                if comment.classoid == address.class_id {
                    self.remove(&comment)?;
                }
            }
        }
        Ok(())
    }
}
