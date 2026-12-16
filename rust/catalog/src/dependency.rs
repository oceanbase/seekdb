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

//! A database-local object address and the two indexed directions of pg_depend.
use super::*;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ObjectAddress {
    pub(crate) class_id: Oid,
    pub(crate) object_id: Oid,
    pub(crate) sub_id: i32,
}

impl ObjectAddress {
    pub(crate) fn whole(class_id: Oid, object_id: Oid) -> Self {
        Self {
            class_id,
            object_id,
            sub_id: 0,
        }
    }

    pub fn relation(oid: Oid) -> Self {
        Self::whole(Class::DEF.oid, oid)
    }
    pub(crate) fn rule(oid: Oid) -> Self {
        Self::whole(Rewrite::DEF.oid, oid)
    }
    pub(crate) fn constraint(oid: Oid) -> Self {
        Self::whole(Constraint::DEF.oid, oid)
    }
    pub(crate) fn namespace(oid: Oid) -> Self {
        Self::whole(Namespace::DEF.oid, oid)
    }
    pub(crate) fn type_definition(oid: Oid) -> Self {
        Self::whole(TypeDefinition::DEF.oid, oid)
    }
    pub(crate) fn default_expr(oid: Oid) -> Self {
        Self::whole(DefaultExpr::DEF.oid, oid)
    }

    pub(crate) fn column(oid: Oid, attnum: i64) -> Result<Self> {
        if attnum <= 0 {
            return Err(Error::InvalidCatalog);
        }
        Ok(Self {
            sub_id: attnum.try_into()?,
            ..Self::relation(oid)
        })
    }

    pub(crate) fn parent(self) -> Self {
        Self { sub_id: 0, ..self }
    }

    #[cfg(test)]
    pub(crate) fn includes(self, other: Self) -> bool {
        self.class_id == other.class_id
            && self.object_id == other.object_id
            && (self.sub_id == 0 || self.sub_id == other.sub_id)
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum DependencyKind {
    Normal,
    Auto,
    Internal,
}

impl DependencyKind {
    fn code(self) -> &'static str {
        match self {
            Self::Normal => "n",
            Self::Auto => "a",
            Self::Internal => "i",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct DependencyEdge {
    pub dependent: ObjectAddress,
    pub referenced: ObjectAddress,
    pub kind: DependencyKind,
}

impl Dependency {
    pub(crate) fn edge(&self) -> Result<DependencyEdge> {
        let address = |class_id, object_id, sub_id| match sub_id {
            0 => Ok(ObjectAddress::whole(class_id, object_id)),
            _ if class_id == Class::DEF.oid => ObjectAddress::column(object_id, sub_id),
            _ => Err(Error::InvalidCatalog),
        };
        Ok(DependencyEdge {
            dependent: address(self.classid, self.objid, self.objsubid)?,
            referenced: address(self.refclassid, self.refobjid, self.refobjsubid)?,
            kind: match self.deptype.as_str() {
                "n" => DependencyKind::Normal,
                "a" => DependencyKind::Auto,
                "i" => DependencyKind::Internal,
                _ => return Err(Error::InvalidCatalog),
            },
        })
    }
}

impl Reader<'_> {
    pub(crate) fn outgoing(self, object: ObjectAddress) -> Result<Vec<Dependency>> {
        self.dependency_rows(Oid(2673), object)
    }

    pub(crate) fn incoming(self, object: ObjectAddress) -> Result<Vec<Dependency>> {
        self.dependency_rows(Oid(2674), object)
    }
}

impl Writer<'_> {
    pub(crate) fn record_dependency(
        self,
        dependent: ObjectAddress,
        referenced: ObjectAddress,
        kind: DependencyKind,
    ) -> Result<()> {
        self.insert(&Dependency {
            _key: i64::from(self.oid()?),
            classid: dependent.class_id,
            objid: dependent.object_id,
            objsubid: dependent.sub_id.into(),
            refclassid: referenced.class_id,
            refobjid: referenced.object_id,
            refobjsubid: referenced.sub_id.into(),
            deptype: kind.code().into(),
        })
    }
}
