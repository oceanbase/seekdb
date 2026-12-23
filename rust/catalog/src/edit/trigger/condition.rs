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

//! The expression and its dependency edges are two views of the same
//! stored tree. Use the same decoder on catalog reads and during recovery.
use super::*;
use crate::DependencyEdge;
use query::codec;

impl Trigger {
    pub(crate) fn qualification(
        &self,
        read: Reader<'_>,
    ) -> Result<Option<(query::Expr, codec::References)>, Error> {
        self.tgqual
            .as_deref()
            .map(|tree| {
                codec::decode_trigger(self.tgrelid, tree.as_bytes(), &read.resolver())
                    .map_err(|_| Error::InvalidCatalog)
            })
            .transpose()
    }

    pub(crate) fn normal_dependencies(
        &self,
        read: Reader<'_>,
    ) -> Result<Vec<ObjectAddress>, Error> {
        // UPDATE OF and WHEN each contribute their own dependency, even
        // when both refer to the same column.
        let mut targets = vec![ObjectAddress::procedure(self.tgfoid)];
        for attr in self.update_attributes(read)? {
            targets.push(ObjectAddress::column(self.tgrelid, attr.attnum)?);
        }
        if let Some((_, mut refs)) = self.qualification(read)? {
            refs.row_types
                .remove(&read.require::<Class>(self.tgrelid)?.reltype);
            let owner = ObjectAddress::relation(self.tgrelid);
            let object = ObjectAddress::whole(Trigger::DEF.oid, self.oid);
            for edge in DependencyEdge::references(object, &refs, None)? {
                if edge.referenced != owner {
                    targets.push(edge.referenced);
                }
            }
        }
        targets.sort_unstable();
        Ok(targets)
    }
}

impl CatalogEdit<'_> {
    pub(super) fn inherited_condition(
        &self,
        source: &Trigger,
        child: Oid,
    ) -> Result<Option<String>, Error> {
        let read = self.writer().read;
        let Some((mut expr, _)) = source.qualification(read)? else {
            return Ok(None);
        };
        let mut map = std::collections::BTreeMap::new();
        for attr in read
            .attributes(source.tgrelid)?
            .into_iter()
            .filter(|a| a.attisdropped == 0)
        {
            let destination = read
                .lookup::<Attribute>(Oid(2658), &relation_name_key(child, &attr.attname))?
                .filter(|a| a.attisdropped == 0)
                .ok_or(Error::InvalidCatalog)?;
            map.insert(attr._id as u64, destination._id as u64);
        }
        let mut invalid = false;
        expr.substitute_columns(&mut |mut var, _| {
            let id = var.catalog_id()?.0;
            if id == crate::TABLE_OID_COLUMN {
                return None;
            }
            let Some(&target) = map.get(&id) else {
                invalid = true;
                return None;
            };
            var.identity = query::ColumnIdentity::Catalog(query::CatalogColumnId(target));
            Some(query::Expr::Column(query::ColumnRef::Column(var)))
        });
        if invalid {
            return Err(Error::InvalidCatalog);
        }
        self.store_condition(child, expr).map(Some)
    }

    pub(super) fn store_condition(
        &self,
        owner: Oid,
        condition: query::Expr,
    ) -> Result<String, Error> {
        let (bytes, refs) = codec::encode_trigger(owner, condition, &self.writer().read.resolver())
            .map_err(|err| match err {
                codec::Error::Catalog(e) => e,
                codec::Error::StaleDefinition => {
                    Error::Transaction(error::transaction::Failure::StaleSchema)
                }
                _ => Error::UnsupportedConstraint,
            })?;
        self.lock_references(&refs)?;
        String::from_utf8(bytes).map_err(|_| Error::InvalidCatalog)
    }
}
