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

//! A partition key can use its own relation's named row type. Change the
//! constructor and stored bounds together after all child layouts are staged.
use super::*;
use crate::partition::{Bound, Datum};
use query::{ColumnIdentity, ColumnRef, Expr, Function, Var};

impl CatalogEdit<'_> {
    pub fn project_partition_records(&self, parent: &PartitionEdit) -> Result<(), Error> {
        let old = self.writer().read;
        let ty = parent.parent.reltype;
        if !(0..parent.map.types().len()).any(|i| parent.map.key_type(i).oid() == ty) {
            return Ok(());
        }
        let id = parent.parent.oid;
        let snapshot = self.writer().tx.view()?;
        let current = Reader {
            snapshot: snapshot.as_ref(),
            ..old
        };
        let class = current.require::<Class>(id)?;
        let schema = current.column_schema(&class)?;
        let Some(change) = self.table_record_change(parent.columns(), &schema, |_| false)? else {
            return Ok(());
        };
        let mut key = old.require::<Partitioned>(id)?;
        let before = key.clone();
        let data = key.partexprs.as_deref().ok_or(Error::InvalidCatalog)?;
        let (mut exprs, _) = query::codec::decode_expressions(id, data.as_bytes(), &old.resolver())
            .map_err(|_| Error::InvalidCatalog)?;
        let metadata = parent.binding_relation(&schema)?.metadata();
        let fields = metadata
            .columns
            .iter()
            .filter(|c| c.visibility == catalog_types::ColumnVisibility::Visible);
        for expr in &mut exprs {
            let Expr::Call {
                function,
                return_type: result,
                operands,
                ..
            } = expr
            else {
                continue;
            };
            if result.oid() != ty {
                continue;
            }
            *operands = match function {
                Function::WholeRow(..) => fields
                    .clone()
                    .map(|c| {
                        Expr::Column(ColumnRef::Column(Var {
                            column_type: c.column_type.clone(),
                            relation: query::RelationIndex(0),
                            identity: ColumnIdentity::Catalog(query::CatalogColumnId(c.id)),
                            width: c.width,
                            generated: c.generated,
                        }))
                    })
                    .collect(),
                Function::Record | Function::RecordLiteral => change
                    .projection
                    .iter()
                    .map(|slot| match slot {
                        Some(i) => operands.get(*i).cloned().ok_or(Error::InvalidCatalog),
                        None => Ok(Expr::Null),
                    })
                    .collect::<Result<_, _>>()?,
                _ => return Err(Error::UnsupportedConstraint),
            };
        }
        let (bytes, _) = query::codec::encode_expressions(id, exprs, &current.resolver())
            .map_err(|_| Error::InvalidCatalog)?;
        key.partexprs = Some(String::from_utf8(bytes).map_err(|_| Error::InvalidCatalog)?);
        let writer = self.writer();
        writer.change(Some(&before), Some(&key))?;
        for (child, bound) in &parent.map.items {
            let mut next = bound.clone();
            let project = |slot: usize, value: &mut Datum| -> Result<(), Error> {
                if parent.map.key_type(slot).oid() == ty {
                    if let Datum::Text(bytes) = value {
                        *bytes = values::record::project(bytes, change.width, &change.projection)
                            .map_err(|_| Error::InvalidCatalog)?;
                    }
                }
                Ok(())
            };
            match &mut next {
                Bound::List(items) => {
                    for item in items {
                        project(0, item)?;
                    }
                }
                Bound::Range(low, high) => {
                    for row in [low, high] {
                        for (slot, value) in row.iter_mut().enumerate() {
                            project(slot, value)?;
                        }
                    }
                }
                Bound::Default | Bound::Hash { .. } => continue,
            }
            let row = current.require::<Class>(*child)?;
            let mut updated = row.clone();
            updated.relpartbound =
                Some(serde_json::to_string(&next).map_err(|_| Error::InvalidCatalog)?);
            writer.change(Some(&row), Some(&updated))?;
        }
        let snapshot = writer.tx.view()?;
        Reader {
            snapshot: snapshot.as_ref(),
            ..old
        }
        .partition_map(&class, &schema)?;
        Ok(())
    }
}
