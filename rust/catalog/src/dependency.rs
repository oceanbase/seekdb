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

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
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
    pub(crate) fn opclass(oid: Oid) -> Self {
        Self::whole(OperatorClass::DEF.oid, oid)
    }
    pub(crate) fn opfamily(oid: Oid) -> Self {
        Self::whole(OperatorFamily::DEF.oid, oid)
    }
    pub(crate) fn procedure(oid: Oid) -> Self {
        Self::whole(Proc::DEF.oid, oid)
    }
    pub(crate) fn row_type(oid: Oid) -> Self {
        Self::whole(TypeDefinition::DEF.oid, oid)
    }
    pub(crate) fn default_expr(oid: Oid) -> Self {
        Self::whole(DefaultExpr::DEF.oid, oid)
    }

    pub fn column(oid: Oid, attnum: i64) -> Result<Self> {
        if attnum <= 0 && attnum != i64::from(crate::ROWID_ATTRIBUTE) {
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
    Extension,
    PartitionPrimary,
    PartitionSecondary,
}

impl DependencyKind {
    fn code(self) -> &'static str {
        match self {
            Self::Normal => "n",
            Self::Auto => "a",
            Self::Internal => "i",
            Self::Extension => "e",
            Self::PartitionPrimary => "P",
            Self::PartitionSecondary => "S",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct DependencyEdge {
    pub dependent: ObjectAddress,
    pub referenced: ObjectAddress,
    pub kind: DependencyKind,
}

impl Class {
    /// CREATE TYPE owns a descriptor relation. For CREATE TABLE and
    /// CREATE VIEW, the relation owns the generated row type instead.
    pub(crate) fn declared_address(&self) -> ObjectAddress {
        if self.relkind == "c" {
            ObjectAddress::row_type(self.reltype)
        } else {
            ObjectAddress::relation(self.oid)
        }
    }

    pub(crate) fn row_type_dependency(&self) -> DependencyEdge {
        let referenced = self.declared_address();
        let dependent = if self.relkind == "c" {
            ObjectAddress::relation(self.oid)
        } else {
            ObjectAddress::row_type(self.reltype)
        };
        DependencyEdge { dependent, referenced, kind: DependencyKind::Internal }
    }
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
                "e" => DependencyKind::Extension,
                "P" => DependencyKind::PartitionPrimary,
                "S" => DependencyKind::PartitionSecondary,
                _ => return Err(Error::InvalidCatalog),
            },
        })
    }
}

impl Reader<'_> {
    /// An element and its automatically generated array share a lock.
    /// An array column references only the array OID in pg_depend.
    pub(crate) fn type_references(self, oid: Oid) -> Result<Vec<Dependency>> {
        let mut uses = self.incoming(ObjectAddress::row_type(oid))?;
        let array = self.require::<TypeDefinition>(oid)?.typarray;
        if array != Oid::INVALID {
            uses.extend(self.incoming(ObjectAddress::row_type(array))?);
        }
        Ok(uses)
    }

}

impl Writer<'_> {
    pub(crate) fn record_dependency(
        self,
        dependent: ObjectAddress,
        referenced: ObjectAddress,
        kind: DependencyKind,
    ) -> Result<()> {
        let edge = DependencyEdge { dependent, referenced, kind };
        self.insert(&edge.record(i64::from(self.oid()?)))
    }
}

impl DependencyEdge {
    pub(crate) fn record(self, key: i64) -> Dependency {
        let Self { dependent, referenced, kind } = self;
        Dependency {
            _key: key,
            classid: dependent.class_id,
            objid: dependent.object_id,
            objsubid: dependent.sub_id.into(),
            refclassid: referenced.class_id,
            refobjid: referenced.object_id,
            refobjsubid: referenced.sub_id.into(),
            deptype: kind.code().into(),
        }
    }

    pub(crate) fn references(
        dependent: ObjectAddress,
        references: &query::codec::References,
        auto_owner: Option<Oid>,
    ) -> crate::Result<Vec<Self>> {
        let mut edges = Vec::new();
        for &oid in &references.constraints {
            edges.push(DependencyEdge {
                dependent,
                referenced: ObjectAddress::constraint(oid),
                kind: DependencyKind::Normal,
            });
        }
        for &oid in &references.row_types {
            edges.push(DependencyEdge {
                dependent,
                referenced: ObjectAddress::row_type(oid),
                kind: DependencyKind::Normal,
            });
        }
        for &oid in &references.operators {
            edges.push(DependencyEdge {
                dependent,
                referenced: ObjectAddress::whole(Operator::DEF.oid, oid),
                kind: DependencyKind::Normal,
            });
        }
        for &oid in &references.procedures {
            edges.push(DependencyEdge {
                dependent,
                referenced: ObjectAddress::procedure(oid),
                kind: DependencyKind::Normal,
            });
        }
        for (&oid, columns) in &references.relations {
            // A check or index belongs to its table, but does not belong
            // to other objects named in its expression.
            let kind = if Some(oid) == auto_owner {
                DependencyKind::Auto
            } else {
                DependencyKind::Normal
            };
            // Built-in objects are pinned. A relation reference is redundant
            // when one or more of its columns already appear in the tree.
            if oid < Oid(crate::FIRST) {
                continue;
            }
            if columns.is_empty() {
                edges.push(DependencyEdge {
                    dependent,
                    referenced: ObjectAddress::relation(oid),
                    kind,
                });
            }
            for &number in columns {
                edges.push(DependencyEdge {
                    dependent,
                    referenced: ObjectAddress::column(oid, number.into())?,
                    kind,
                });
            }
        }
        Ok(edges)
    }
}
