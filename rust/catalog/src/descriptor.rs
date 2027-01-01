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
use catalog_types::column_history::ColumnDefinition;
use catalog_types::native_table::{decode_kind, encode_kind, ColumnLifetime, VersionedColumn};
use sql_types::SqlType;

pub use catalog_types::{ROWID_ATTRIBUTE, ROWID_COLUMN, ROWID_NAME};
/// Version and relation attributes have no storage ID. Their bound IDs
/// are sign-extended negative attribute numbers.
pub const XMIN_NAME: &str = "xmin";
pub const XMIN_COLUMN: u64 = (-2_i16) as u64;
pub const CMIN_COLUMN: u64 = (-3_i16) as u64;
pub const CMAX_COLUMN: u64 = (-5_i16) as u64;
pub const XMAX_COLUMN: u64 = (-4_i16) as u64;
pub const TABLE_OID_NAME: &str = "tableoid";
pub const TABLE_OID_ATTRIBUTE: i16 = -6;
pub const TABLE_OID_COLUMN: u64 = TABLE_OID_ATTRIBUTE as u64;
const SYSTEM_ATTRIBUTES: &[(i16, &str, Oid)] = &[
    (TABLE_OID_ATTRIBUTE, TABLE_OID_NAME, Oid::OID),
    (CMAX_COLUMN as i16, "cmax", Oid::CID),
    (XMAX_COLUMN as i16, "xmax", Oid::XID),
    (CMIN_COLUMN as i16, "cmin", Oid::CID),
    (XMIN_COLUMN as i16, XMIN_NAME, Oid::XID),
];

pub fn is_system_column(name: &[u8]) -> bool {
    name == b"ctid" || name == ROWID_NAME.as_bytes() || SYSTEM_ATTRIBUTES.iter().any(|(_, n, _)| n.as_bytes() == name)
}

impl Database {
    pub(crate) fn new(oid: Oid, name: String, owner: Oid) -> Self {
        Self {
            dattablespace: Oid(1663),
            oid, datname: name, datdba: owner, datistemplate: 0, datallowconn: 1, datconnlimit: -1,
            encoding: 6, datlocprovider: "b".into(), datcollate: "C".into(), datctype: "C".into(),
            datfrozenxid: 0, datminmxid: 0, datcollversion: None,
            datlocale: Some("C".into()), daticurules: None, datacl: None,
        }
    }
}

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
            relam: Oid(match kind { "r" => 2, "i" | "I" => 403, _ => 0 }),
            reltuples: (-1.0f32).into(),
            relchecks: 0,
            relhastriggers: 0,
            relrowsecurity: 0,
            relforcerowsecurity: 0,
            reltablespace: Oid::INVALID,
            reloftype: Oid::INVALID,
            reltoastrelid: Oid::INVALID,
            relreplident: if matches!(kind, "r" | "p") { "d" } else { "n" }.into(),
            reloptions: None,
            relacl: None,
            relisshared: 0,
            relpersistence: "p".into(),
            relispartition: 0,
            relhassubclass: 0,
            relpartbound: None,
            relhasrules: (kind == "v").into(),
            // Storage has neither heap visibility maps nor a vacuum freeze horizon.
            relpages: 0, relallvisible: 0, relallfrozen: 0, relfrozenxid: 0, relminmxid: 0,
            relispopulated: 1,
            _revision: 1,
            _index_revisions: 0,
            _generation: 0,
            _ranges: Vec::new(),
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
            typisdefined: 1, typinput: Oid::INVALID, typoutput: Oid::INVALID,
            typmodin: Oid::INVALID, typmodout: Oid::INVALID,
            typstorage: "x".into(),
            typalign: "d".into(),
            typdelim: ",".into(),
            typispreferred: 0,
            typowner: self.relowner, typdefault: None, typdefaultbin: None, typacl: None,
            typnotnull: 0, typbasetype: Oid::INVALID, typtypmod: -1,
            typelem: Oid::INVALID,
            typarray: Oid::INVALID,
        }
    }

    /// System attributes describe tuple metadata. They have neither a
    /// physical user column nor an entry in the relation's row type.
    pub(crate) fn system_attributes(&self) -> impl Iterator<Item = Attribute> {
        let rel = self.oid;
        let table = matches!(self.relkind.as_str(), "r" | "p" | "f" | "S" | "t");
        SYSTEM_ATTRIBUTES.iter().filter(move |_| table).map(move |&(num, name, ty)| {
            Attribute::catalog_column(rel, num, name, ty)
        })
    }

    pub(crate) fn stores_rowid(&self, schema: &VersionedColumns) -> bool {
        self.oid >= Oid(FIRST) && self.relkind == "r"
            && schema.columns.first().is_some_and(|c| !c.definition.visible
                && c.definition.storage.id == ROWID_COLUMN && c.definition.key_position == 1)
    }

    pub fn root(&self, db: DatabaseId) -> Result<TabletId> {
        if self.relfilenode.0 == 0 {
            return Err(Error::InvalidCatalog);
        }
        Ok(db.tablet(self.relfilenode))
    }
}

impl Attribute {
    pub(crate) fn key_for(rel: Oid, num: i16) -> i64 {
        (i64::from(rel) << 16) | i64::from(num as u16)
    }

    pub(crate) fn is_system_number(num: i64) -> bool {
        num == i64::from(ROWID_ATTRIBUTE)
            || SYSTEM_ATTRIBUTES.iter().any(|&(n, _, _)| i64::from(n) == num)
    }

    pub(crate) fn rowid(rel: Oid) -> Self {
        let mut attr = Self::catalog_column(rel, ROWID_ATTRIBUTE, ROWID_NAME, Oid::INT8);
        attr._id = ROWID_COLUMN as i64;
        attr
    }

    pub(crate) fn catalog_column(rel: Oid, num: i16, name: &str, ty: Oid) -> Self {
        Attribute {
            _key: Self::key_for(rel, num),
            attrelid: rel,
            attname: name.into(),
            attnum: num.into(),
            atttypid: ty,
            attlen: ty.len_bytes().into(),
            attalign: ty.alignment().into(),
            attstorage: ty.storage().into(),
            attcompression: String::new(),
            attstattarget: None,
            attoptions: None,
            attfdwoptions: None,
            attacl: None,
            attnotnull: 1,
            atthasdef: 0,
            atthasmissing: 0,
            attmissingval: None,
            attidentity: String::new(),
            attgenerated: String::new(),
            attislocal: 1,
            attinhcount: 0,
            attisdropped: 0,
            atttypmod: -1,
            attcollation: Oid::INVALID,
            _id: 0,
            _kind: 0,
            _key_position: 0,
            _added: 0,
            _dropped: 0,
            _size: 0,
            _precision: 0,
            _scale: 0,
            _missing: Vec::new(),
            _has_missing: 0,
            _virtual: 0,
        }
    }

    pub(crate) fn set_inherited(&mut self, inherited: bool) {
        self.attislocal = i64::from(!inherited);
        self.attinhcount = i64::from(inherited);
    }

    // A dropped column is no longer part of the parent/child mapping.
    // Its tombstone retains the membership it had when it was dropped.
    pub(crate) fn table_column(class: &Class, num: usize, column: &VersionedColumn, old: Option<&Self>) -> Result<Self> {
        let mut attr = Self::new(class.oid, num, column)?;
        if attr.attisdropped == 0 {
            attr.attacl = old.and_then(|prev| prev.attacl.clone());
            attr.attfdwoptions = old.and_then(|prev| prev.attfdwoptions.clone());
            attr.attstattarget = old.and_then(|prev| prev.attstattarget);
            // The internal version is the generation that introduced this
            // attribute, independent of user changes to planner estimates.
            attr.attoptions = old.and_then(|prev| prev.attoptions.clone())
                .or_else(|| Some(format!("{{pg_attver={}}}", column.lifetime.added)));
        }
        let inherited = if attr.attisdropped != 0 {
            old.is_some_and(|prev| prev.attinhcount != 0)
        } else {
            class.relispartition != 0
        };
        if !inherited && attr.attisdropped == 0 {
            if let Some(prev) = old {
                attr.attislocal = prev.attislocal;
                attr.attinhcount = prev.attinhcount;
            }
        } else {
            attr.set_inherited(inherited);
        }
        Ok(attr)
    }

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
        // DROP clears atttypid. The physical layout still describes the
        // column and must produce the same storage attributes after reopen.
        use catalog_types::column_history::ColumnKind;
        let (attlen, attalign, attstorage) = match d.data_type {
            ColumnKind::Composite => (-1, "d", "x"),
            ColumnKind::Range => (-1, "i", "x"),
            ColumnKind::NamedEnum => (4, "i", "p"),
            _ => {
                let storage = if dropped { d.data_type.declared_type(d.size) } else { Some(ty.base_type().clone()) }
                    .and_then(|ty| ty.builtin()).ok_or(Error::InvalidCatalog)?;
                (storage.len_bytes().into(), storage.alignment(), storage.storage())
            }
        };
        let attmissingval = if !dropped && c.lifetime.added != 0 && s.has_original_default {
            let value = row_store::decode_default(ty, &s.original_default).map_err(|_| Error::InvalidCatalog)?;
            let source = ty.base_type().oid();
            let text = values::text_output::type_output(&value, source)
                .map_err(|_| Error::InvalidCatalog)?;
            Some(sql_types::postgres::encode_text_array([text]))
        } else {
            None
        };
        Ok(Self {
            atthasmissing: attmissingval.is_some().into(),
            attmissingval,
            _key: (i64::from(rel) << 16) | attnum,
            attrelid: rel,
            attname,
            attnum,
            atttypid: if dropped { Oid::INVALID } else { ty.oid() },
            attnotnull: (!d.nullable && !dropped).into(),
            atthasdef: (s.has_current_default && !dropped).into(),
            attidentity: match &d.identity {
                Some(identity) if !dropped => if identity.always { "a" } else { "d" },
                _ => "",
            }.into(),
            attgenerated: if dropped || !d.generated {
                ""
            } else if s.virtual_only {
                "v"
            } else {
                "s"
            }.into(),
            attislocal: 1,
            attinhcount: 0,
            attisdropped: dropped.into(),
            atttypmod: if dropped { ty.base_type() } else { ty }.typmod().into(),
            attcollation: ty.collation_oid(),
            attlen,
            attalign: attalign.into(),
            attstorage: d.storage_strategy.map_or(attstorage, |s| s.code()).into(),
            attcompression: match d.compression {
                Some(catalog_types::column_history::CompressionMethod::Pglz) => "p".into(),
                None => String::new(),
            },
            attstattarget: None,
            attoptions: None,
            attfdwoptions: None,
            attacl: None,
            _kind: encode_kind(d.data_type).map_err(|_| Error::InvalidCatalog)?,
            _key_position: d.key_position,
            _id: s.id.try_into()?,
            _added: c.lifetime.added.into(),
            _dropped: c.lifetime.dropped.unwrap_or(0).into(),
            _size: d.size.into(),
            _precision: s.precision.into(),
            _scale: s.scale.into(),
            _missing: s.original_default.clone(),
            _has_missing: s.has_original_default.into(),
            _virtual: s.virtual_only.into(),
        })
    }

    pub(crate) fn type_ref(&self, r: Reader<'_>) -> Result<SqlType> {
        r.resolver().resolve_type(self.atttypid, self.atttypmod.try_into()?, self.attcollation)
    }

    pub(crate) fn definition_for_create(&self, r: Reader<'_>, owner: &Class) -> Result<ColumnDefinition> {
        if owner.relkind != "v" {
            return Ok(self.column(r)?.definition);
        }
        // Views expose SQL attributes without physical column metadata.
        let ty = self.type_ref(r)?;
        let (kind, size) = catalog_types::column_history::ColumnKind::from_type(&ty)
            .ok_or(Error::UnsupportedView)?;
        let mut def = ColumnDefinition::for_create(
            self._id, self.attname.as_bytes().to_vec(), kind, size, 0, true,
        );
        def.sql_type = Some(ty);
        Ok(def)
    }

    pub(crate) fn column(&self, r: Reader<'_>) -> Result<VersionedColumn> {
        let kind = decode_kind(self._kind).map_err(|_| Error::InvalidCatalog)?;
        let mut definition = ColumnDefinition::for_create(
            self._id,
            self.attname.as_bytes().to_vec(),
            kind,
            self._size.try_into()?,
            self._key_position,
            self.attnotnull == 0,
        );
        // Dropped composite columns retain the text payload but lose their catalog identity.
        let range = kind == catalog_types::column_history::ColumnKind::Range;
        let composite = kind == catalog_types::column_history::ColumnKind::Composite;
        let enumeration = kind == catalog_types::column_history::ColumnKind::NamedEnum;
        let ty = if self.attisdropped == 0 {
            self.type_ref(r)?
        } else if self.atttypid != Oid::INVALID {
            return Err(Error::InvalidCatalog);
        } else if enumeration {
            Oid::INT8.sql_type()
        } else if composite || range {
            SqlType::from_catalog(Oid::TEXT, -1, Oid::INVALID).ok_or(Error::InvalidCatalog)?
        } else {
            let expected = definition.sql_type.as_ref().ok_or(Error::InvalidCatalog)?;
            r.resolver().resolve_type(expected.oid(), self.atttypmod.try_into()?, self.attcollation)?
        };
        definition.sql_type = Some(if enumeration {
            if self.attisdropped == 0 && !ty.base_type().is_named_enum() {
                return Err(Error::InvalidCatalog);
            }
            ty
        } else if range {
            if self.attisdropped == 0 && ty.range_subtype().is_none() {
                return Err(Error::InvalidCatalog);
            }
            ty
        } else if composite {
            if self.attisdropped == 0 && !ty.base_type().is_composite() && ty.base_type().record_element().is_none() {
                return Err(Error::InvalidCatalog);
            }
            ty
        } else {
            let expected = definition.sql_type.as_ref().ok_or(Error::InvalidCatalog)?;
            // Numeric, clock, bit-string and array element modifiers live in pg_attribute. Their
            // storage kinds describe the carrier, not an occurrence's typmod.
            let catalog_modifier = expected.oid().accepts_time_precision() || matches!(expected.oid(), Oid::BPCHAR_ARRAY | Oid::VARCHAR_ARRAY | Oid::BIT_ARRAY | Oid::VARBIT_ARRAY | Oid::NUMERIC_ARRAY | Oid::NUMERIC | Oid::BIT | Oid::VARBIT | Oid::INTERVAL);
            if ty.base_type().oid() != expected.oid()
                || (!catalog_modifier && ty.base_type().typmod() != expected.typmod())
            {
                return Err(Error::InvalidCatalog);
            }
            if !catalog_modifier && !ty.is_domain() && (expected.is_lob() || expected.is_varbinary()) {
                if ty.collation_oid() == expected.collation_oid() {
                    expected.clone()
                } else {
                    expected.with_collation_oid(ty.collation_oid()).ok_or(Error::InvalidCatalog)?
                }
            } else {
                ty
            }
        });
        use catalog_types::column_history::StorageStrategy;
        definition.compression = match self.attcompression.as_str() {
            "" => None,
            "p" => Some(catalog_types::column_history::CompressionMethod::Pglz),
            _ => return Err(Error::InvalidCatalog),
        };
        definition.storage_strategy = Some(match self.attstorage.as_str() {
            "p" => StorageStrategy::Plain,
            "e" => StorageStrategy::External,
            "x" => StorageStrategy::Extended,
            "m" => StorageStrategy::Main,
            _ => return Err(Error::InvalidCatalog),
        });
        if !self.attidentity.is_empty() {
            definition.identity = Some(Box::new(r.identity(self, definition.data_type)?));
        }
        definition.storage.virtual_only = self._virtual != 0;
        definition.generated = match self.attgenerated.as_str() {
            "" => false,
            "s" | "v" if self.atthasdef != 0 && self.attisdropped == 0
                && (self.attgenerated == "v") == definition.storage.virtual_only => true,
            _ => return Err(Error::InvalidCatalog),
        };
        let s = &mut definition.storage;
        s.precision = self._precision.try_into()?;
        s.scale = self._scale.try_into()?;
        s.original_default = self._missing.clone();
        s.has_original_default = self._has_missing != 0;
        if self.atthasdef != 0 {
            let row = r.attribute_default(self.attrelid, self.attnum)?;
            s.has_current_default = true;
            s.current_default_is_expression = true;
            s.current_default = row.adbin.into_bytes();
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
    pub(crate) fn column_schema(self, c: &Class) -> Result<VersionedColumns> {
        let attrs = self.attributes(c.oid)?;
        if attrs.len() != usize::try_from(c.relnatts)?
            || !matches!(c.relkind.as_str(), "r" | "p" | "f" | "c")
            || c.oid < Oid(FIRST)
        {
            return Err(Error::InvalidCatalog);
        }
        let mut columns = Vec::new();
        if c.relkind != "c" && !attrs.iter().any(|a| a._key_position != 0) {
            columns.push(VersionedColumn {
                definition: catalog_types::native_table::row_id(),
                lifetime: ColumnLifetime {
                    added: 0,
                    dropped: None,
                },
            });
        }
        for (i, a) in attrs.iter().enumerate() {
            if a.attnum != i as i64 + 1 || a.attrelid != c.oid {
                return Err(Error::InvalidCatalog);
            }
            columns.push(a.column(self)?);
        }
        // NOT VALID must reject new NULLs without promising the optimizer
        // that every historical tuple already satisfies the constraint.
        if attrs.iter().any(|a| a.attnotnull != 0) {
            for row in self.children::<Constraint>(Oid(2665), c.oid)? {
                if row.contype != "n" || row.convalidated != 0 { continue; }
                let attr = self.required_column(&row)?;
                let column = columns.iter_mut().find(|c| c.definition.id == attr._id)
                    .ok_or(Error::InvalidCatalog)?;
                column.definition.not_null_enabled = true;
                column.definition.not_null_validated = false;
            }
        }
        Ok(VersionedColumns {
            generation: c._generation.try_into()?,
            columns,
        })
    }

    pub fn open(self, c: &Class) -> Result<Table> {
        if c.relkind != "r" {
            return Err(Error::WrongObjectType);
        }
        self.open_with_columns(c, self.column_schema(c)?)
    }

    pub(crate) fn open_with_columns(self, c: &Class, schema: VersionedColumns) -> Result<Table> {
        let mut indexes = Vec::new();
        let mut primary_name = None;
        let mut primary_index_oid = None;
        let mut primary_rebuilds = 0;
        if c.relhasindex != 0 {
            for entry in self.index_entries(c.oid)? {
                let idx = self.require::<Class>(entry.indexrelid)?;
                if entry.is_clustered_key(&idx) {
                    primary_name = Some(idx.relname);
                    primary_index_oid = Some(idx.oid);
                    primary_rebuilds = idx._index_revisions;
                    continue;
                }
                let crate::index_keys::StoredKeys { parts, predicate, .. } = self.index_parts(&entry)?;
                let column = match parts.first() {
                    Some(crate::IndexPart::Included(_)) => return Err(Error::InvalidCatalog),
                    Some(IndexPart::Column(id, _)) => *id,
                    Some(IndexPart::Expression(_, _)) => 0,
                    None => entry._column.try_into()?,
                };
                indexes.push(Index {
                    timing: if entry.indimmediate != 0 {
                        crate::ConstraintTiming::Immediate
                    } else {
                        self.children::<Constraint>(Oid(2665), c.oid)?.iter()
                            .find(|key| key.conindid == entry.indexrelid && matches!(key.contype.as_str(), "p" | "u" | "x"))
                            .ok_or(Error::InvalidCatalog)?.timing()
                    },
                    access: self.index_access(idx.relam, &entry)?,
                    exclusion: entry.indisexclusion != 0,
                    primary: entry.indisprimary != 0,
                    oid: entry.indexrelid,
                    predicate,
                    parts,
                    valid: entry.indisvalid != 0, catalog_encoding: None,
                    tablet: idx.root(self.db)?,
                    name: idx.relname.into_bytes(),
                    column,
                    nulls_not_distinct: entry.indnullsnotdistinct != 0,
                    unique: entry.indisunique != 0 || entry.indisexclusion != 0,
                });
            }
        }
        let mut record_types = Vec::new();
        for column in &schema.columns {
            if !column.lifetime.contains(schema.generation) { continue; }
            let Some(ty) = column.definition.sql_type.as_ref().map(SqlType::base_type) else { continue };
            if ty.domain_array_storage().is_some() { continue; }
            let Some(record) = ty.record_element().or_else(|| ty.is_composite().then_some(ty.oid())) else { continue };
            if !record_types.iter().any(|(oid, _)| *oid == ty.oid()) {
                let fields = self.resolver().composite_fields(record)?;
                record_types.push((ty.oid(), fields.into_iter().map(|(_, ty)| ty).collect()));
            }
        }
        Ok(Table {
            index_owner: indexes.iter().any(|index| index.predicate.is_some()
                || index.parts.iter().any(|key| matches!(key, IndexPart::Expression(..))))
                .then(|| self.resolver().user_name(c.relowner)).transpose()?,
            compiler: self.compiler,
            record_types,
            name: c.relname.clone(),
            primary_name,
            primary_index_oid,
            primary_rebuilds,
            oid: c.oid,
            tablet: c.root(self.db)?,
            revision: NonZeroU64::new(c._revision.try_into()?).ok_or(Error::InvalidCatalog)?,
            index_revisions: c._index_revisions.try_into()?,

            schema,
            indexes,
        })
    }
}
