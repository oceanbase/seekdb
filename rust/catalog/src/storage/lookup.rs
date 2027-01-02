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

//! Typed access to catalog indexes. Keep the choice of index and the
//! encoding of its search key together for DDL and SQL resolution.
//! Visibility and caching come from the calling Reader.

use super::*;
use crate::ObjectAddress;

impl<'a> Reader<'a> {
    pub(crate) fn database_by_name(self, name: &str) -> Result<Option<Database>> {
        self.lookup(Database::NAME_INDEX, name.as_bytes())
    }

    pub(crate) fn database(self, name: &str) -> Result<Reader<'a>> {
        let database = self
            .database_by_name(name)?
            .ok_or(Error::DatabaseNotFound)?;
        self.open_database(&database)
    }

    pub(crate) fn open_database(self, database: &Database) -> Result<Reader<'a>> {
        if database.oid == Oid::INVALID || database.datallowconn != 1 {
            return Err(Error::InvalidCatalog);
        }
        Ok(Reader {
            db: DatabaseId(database.oid.0),
            ..self
        })
    }

    pub(crate) fn namespace_by_name(self, name: &str) -> Result<Option<Namespace>> {
        self.lookup(Namespace::NAME_INDEX, name.as_bytes())
    }

    pub(crate) fn namespace(self, name: &str) -> Result<Option<Oid>> {
        // The system schema is permanent. Resolve its identity even
        // when private DDL excludes the shared name-index cache slot.
        match name {
            "pg_catalog" => Ok(Some(crate::PG_CATALOG)),
            "public" => Ok(Some(Oid(2200))),
            _ => Ok(self.namespace_by_name(name)?.map(|row| row.oid)),
        }
    }

    pub(crate) fn class(self, name: &str, namespace: Oid) -> Result<Option<Class>> {
        self.lookup(Class::NAME_INDEX, &qualified(name, namespace))
    }

    /// LOCK and ALTER must visit siblings in the same order.
    pub(crate) fn children_in_lock_order(self, parent: Oid) -> Result<Vec<Inheritance>> {
        let mut links = self.children::<Inheritance>(Oid(2187), parent)?;
        links.sort_unstable_by_key(|link| link.inhrelid);
        Ok(links)
    }

    /// A tuple descriptor uses positive attnums only, including dropped
    /// slots. The high bit of the packed int2 distinguishes system columns.
    pub(crate) fn attributes(self, rel: Oid) -> Result<Vec<Attribute>> {
        self.attribute_range(rel, 1 << 15)
    }

    pub(crate) fn all_attributes(self, rel: Oid) -> Result<Vec<Attribute>> {
        self.attribute_range(rel, 1 << 16)
    }

    fn attribute_range(self, rel: Oid, end: i64) -> Result<Vec<Attribute>> {
        let base = i64::from(rel) << 16;
        self.primary_range(&key(base), Some(&key(base + end)))
    }

    pub(crate) fn attribute_default(self, relation: Oid, number: i64) -> Result<DefaultExpr> {
        self.lookup(DefaultExpr::ATTRIBUTE_INDEX, &pair(relation, number))?
            .ok_or(Error::InvalidCatalog)
    }

    pub(crate) fn constraints(self, relation: Oid) -> Result<Vec<Constraint>> {
        self.children(Constraint::RELATION_INDEX, relation)
    }

    pub(crate) fn index_entries(self, relation: Oid) -> Result<Vec<IndexEntry>> {
        self.children(IndexEntry::RELATION_INDEX, relation)
    }

    pub(crate) fn rewrite_rule(self, relation: Oid, name: &str) -> Result<Option<Rewrite>> {
        self.lookup(Rewrite::RELATION_NAME_INDEX, &relation_name_key(relation, name))
    }

    pub(crate) fn outgoing(self, object: ObjectAddress) -> Result<Vec<Dependency>> {
        self.dependency_rows(Dependency::DEPENDER_INDEX, object)
    }

    pub(crate) fn incoming(self, object: ObjectAddress) -> Result<Vec<Dependency>> {
        self.dependency_rows(Dependency::REFERENCE_INDEX, object)
    }

    pub(crate) fn type_by_name(self, name: &str, namespace: Oid) -> Result<Option<TypeDefinition>> {
        self.lookup(TypeDefinition::NAME_INDEX, &qualified(name, namespace))
    }

    pub(crate) fn collation_by_name(
        self,
        name: &str,
        encoding: i64,
        namespace: Oid,
    ) -> Result<Option<Collation>> {
        self.lookup(
            Collation::NAME_INDEX,
            &collation_key(name, encoding, namespace),
        )
    }

    /// The unique pg_enum index yields the members in sort order, including
    /// newly inserted positions that differ from the order of their OIDs.
    pub(crate) fn enum_members(self, oid: Oid) -> Result<Vec<EnumMember>> {
        let members = self.children::<EnumMember>(EnumMember::ORDER_INDEX, oid)?;
        if !members.is_sorted_by(|a, b| a.enumsortorder.value() < b.enumsortorder.value())
            || members
                .iter()
                .any(|m| m.enumtypid != oid || m.oid < Oid(FIRST) || m._created <= 0 || m._created as usize > members.len())
        {
            return Err(Error::InvalidCatalog);
        }
        Ok(members)
    }

    pub(crate) fn procedure_by_signature(
        self,
        name: &str,
        arguments: &[Oid],
        namespace: Oid,
    ) -> Result<Option<Proc>> {
        let key = procedure_key(name, &argument_vector(arguments), namespace);
        self.lookup(Proc::SIGNATURE_INDEX, &key)
    }

    pub(crate) fn procedures_named(self, name: &str) -> Result<Vec<Proc>> {
        self.named(Proc::SIGNATURE_INDEX, name)
    }

    pub(crate) fn operator_by_signature(
        self,
        name: &str,
        left: Oid,
        right: Oid,
        namespace: Oid,
    ) -> Result<Option<Operator>> {
        let key = operator_key(name, left, right, namespace);
        self.lookup(Operator::SIGNATURE_INDEX, &key)
    }

    pub(crate) fn operators_named(self, name: &str) -> Result<Vec<Operator>> {
        self.named(Operator::SIGNATURE_INDEX, name)
    }

    pub(crate) fn cast_by_types(self, source: Oid, target: Oid) -> Result<Option<Cast>> {
        self.lookup(Cast::SOURCE_TARGET_INDEX, &pair(source, target.into()))
    }
}
