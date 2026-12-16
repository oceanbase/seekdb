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

use super::*;
use catalog_types::column_history::{ColumnDefinition, ColumnKind};
use catalog_types::native_table::{decode_kind, encode_kind, ColumnLifetime, VersionedColumn};

impl Class {
    pub fn relation(
        oid: Oid,
        name: &str,
        namespace: Oid,
        filenode: LocalTabletId,
        kind: &str,
        reltype: Oid,
        natts: usize,
    ) -> Self {
        Self {
            oid,
            relname: name.into(),
            relnamespace: namespace,
            reltype,
            relowner: Oid(10),
            relfilenode: filenode,
            relkind: kind.into(),
            relnatts: natts as i64,
            relhasindex: 0,
            relisshared: 0,
            relpersistence: "p".into(),
            relispartition: 0,
            relhasrules: (kind == "v").into(),
            _revision: 1,
            _generation: 0,
        }
    }

    pub fn row_type(&self) -> TypeDefinition {
        TypeDefinition {
            oid: self.reltype,
            typname: self.relname.clone(),
            typnamespace: self.relnamespace,
            typtype: "c".into(),
            typrelid: self.oid,
            typlen: -1,
            typcollation: Oid::INVALID,
            typcategory: "C".into(),
            typispreferred: 0,
        }
    }

    pub fn root(&self, db: DatabaseId) -> Result<TabletId> {
        if self.relfilenode.0 == 0 {
            return Err(Error::InvalidCatalog);
        }
        Ok(db.tablet(self.relfilenode))
    }
}

impl Attribute {
    pub fn new(rel: Oid, num: usize, c: &VersionedColumn) -> Result<Self> {
        let d = &c.definition;
        let s = &d.storage;
        let attnum = i64::from(u16::try_from(num)?);
        let dropped = c.lifetime.dropped.is_some();
        let attname = if dropped {
            format!("........pg.dropped.{num}........")
        } else {
            String::from_utf8(d.name.clone()).map_err(|_| Error::InvalidCatalog)?
        };
        let ty = d.sql_type.as_ref().ok_or(Error::InvalidCatalog)?;
        if ty.oid() == Oid::INVALID {
            return Err(Error::InvalidCatalog);
        }
        Ok(Self {
            _key: (i64::from(rel) << 16) | attnum,
            attrelid: rel,
            attname,
            attnum,
            atttypid: if dropped { Oid::INVALID } else { ty.oid() },
            attnotnull: (!d.nullable && !dropped).into(),
            atthasdef: (s.has_current_default && !dropped).into(),
            attisdropped: dropped.into(),
            atttypmod: ty.typmod().into(),
            attcollation: ty.collation_oid(),
            _kind: encode_kind(d.data_type)
                .map_err(|_| Error::InvalidCatalog)?
                .into(),
            _key_position: d.key_position,
            _id: s.id.try_into()?,
            _added: c.lifetime.added.into(),
            _dropped: c.lifetime.dropped.unwrap_or(0).into(),
            _size: d.size.into(),
            _precision: s.precision.into(),
            _scale: s.scale.into(),
            _missing: s.original_default.clone(),
            _has_missing: s.has_original_default.into(),
        })
    }

    /// The native row codec constrains the type and size, while a column
    /// can specify its own collation independently of the type default.
    pub(crate) fn declaration(&self, resolver: Resolver<'_, '_>) -> Result<::sql_types::SqlType> {
        let typmod = self.atttypmod.try_into()?;
        // Catalog relations have fixed codecs shared across different SQL
        // identities (e.g. OID, int8 and regproc).
        if self.attrelid < Oid(FIRST) {
            return resolver.resolve_type(self.atttypid, typmod, self.attcollation);
        }
        let kind = decode_kind(self._kind.try_into()?).map_err(|_| Error::InvalidCatalog)?;
        let expected = kind
            .declared_type(self._size.try_into()?)
            .ok_or(Error::InvalidCatalog)?;
        let oid = match self.attisdropped {
            0 if self.atttypid == expected.oid() => self.atttypid,
            1 if self.atttypid == Oid::INVALID => expected.oid(),
            _ => return Err(Error::InvalidCatalog),
        };
        if typmod != expected.typmod()
            || (self.attcollation == Oid::INVALID) != (expected.collation_oid() == Oid::INVALID)
        {
            return Err(Error::InvalidCatalog);
        }
        let ty = resolver.resolve_type(oid, typmod, self.attcollation)?;
        // BYTEA and TEXT do not encode the storage limit in their PG typmod.
        if ty.collation_oid() == expected.collation_oid() {
            Ok(expected)
        } else {
            expected
                .with_collation_oid(ty.collation_oid())
                .ok_or(Error::InvalidCatalog)
        }
    }

    fn column(&self, r: Reader<'_>) -> Result<VersionedColumn> {
        let kind = decode_kind(self._kind.try_into()?).map_err(|_| Error::InvalidCatalog)?;
        let declaration = self.declaration(r.resolver())?;
        let kind = match (kind, declaration.text_collation()) {
            (ColumnKind::Varchar(_), Some(rule)) => ColumnKind::Varchar(rule),
            (ColumnKind::Char(_), Some(rule)) => ColumnKind::Char(rule),
            (ColumnKind::Text(tier, _), Some(rule)) => ColumnKind::Text(tier, rule),
            (kind, _) => kind,
        };
        let mut definition = ColumnDefinition::for_create(
            self._id,
            self.attname.as_bytes().to_vec(),
            kind,
            self._size.try_into()?,
            self._key_position,
            self.attnotnull == 0,
        );
        // A dropped attribute publishes OID 0, but old rows still need the
        // original declaration to interpret this column in earlier layouts.
        definition.sql_type = Some(declaration);
        let s = &mut definition.storage;
        s.precision = self._precision.try_into()?;
        s.scale = self._scale.try_into()?;
        s.original_default = self._missing.clone();
        s.has_original_default = self._has_missing != 0;
        if self.atthasdef != 0 {
            let row = r
                .lookup::<DefaultExpr>(Oid(2656), &pair(self.attrelid, self.attnum))?
                .ok_or(Error::InvalidCatalog)?;
            s.has_current_default = true;
            s.current_default = row.adbin;
        }
        Ok(VersionedColumn {
            definition,
            lifetime: ColumnLifetime {
                added: self._added.try_into()?,
                dropped: if self.attisdropped != 0 {
                    Some(self._dropped.try_into()?)
                } else {
                    None
                },
            },
        })
    }
}

impl Reader<'_> {
    pub(crate) fn table_attributes(self, c: &Class) -> Result<Vec<Attribute>> {
        let attrs = self.attributes(c.oid)?;
        if attrs.len() != usize::try_from(c.relnatts)?
            || attrs
                .iter()
                .enumerate()
                .any(|(i, a)| a.attnum != i as i64 + 1 || a.attrelid != c.oid)
        {
            return Err(Error::InvalidCatalog);
        }
        Ok(attrs)
    }

    pub fn open(self, c: &Class) -> Result<Table> {
        if c.relkind != "r" || c.oid < Oid(FIRST) {
            return Err(Error::InvalidCatalog);
        }
        let attrs = self.table_attributes(c)?;
        let mut columns = Vec::new();
        if !attrs.iter().any(|a| a._key_position != 0) {
            columns.push(VersionedColumn {
                definition: catalog_types::native_table::row_id(),
                lifetime: ColumnLifetime {
                    added: 0,
                    dropped: None,
                },
            });
        }
        for a in &attrs {
            columns.push(a.column(self)?);
        }
        let mut indexes = Vec::new();
        let mut primary_name = None;
        if c.relhasindex != 0 {
            for entry in self.children::<IndexEntry>(Oid(2678), c.oid)? {
                let idx = self.require::<Class>(entry.indexrelid)?;
                if entry.indisprimary != 0 {
                    primary_name = Some(idx.relname);
                    continue;
                }
                indexes.push(Index {
                    oid: entry.indexrelid,
                    encoding: row_store::IndexEncoding::Signed,
                    tablet: idx.root(self.db)?,
                    name: idx.relname.into_bytes(),
                    column: entry._column.try_into()?,
                    unique: entry.indisunique != 0,
                });
            }
        }
        Ok(Table {
            name: c.relname.clone(),
            primary_name,
            oid: c.oid,
            tablet: c.root(self.db)?,
            revision: NonZeroU64::new(c._revision.try_into()?).ok_or(Error::InvalidCatalog)?,
            schema: VersionedColumns {
                generation: c._generation.try_into()?,
                columns,
            },
            indexes,
        })
    }
}
