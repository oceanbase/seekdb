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
use catalog_types::column_history::{ColumnDefinition, ColumnKind, Identity, SequenceOptions};
use catalog_types::native_table::{ColumnLifetime, VersionedColumn};
use sql_types::{postgres::Oid, IntegerWidth};

impl Sequence {
    pub(crate) fn specification(&self) -> SequenceOptions {
        SequenceOptions {
            start: self.seqstart,
            first: self._first,
            increment: self.seqincrement,
            min: self.seqmin,
            max: self.seqmax,
            cycle: self.seqcycle != 0,
        }
    }

    pub(crate) fn attributes(&self) -> Result<Vec<Attribute>> {
        let fields = [
            (
                "last_value",
                ColumnKind::Signed(IntegerWidth::I64),
                Oid::INT8,
            ),
            (
                "log_cnt",
                ColumnKind::Signed(IntegerWidth::I64),
                Oid::INT8,
            ),
            ("is_called", ColumnKind::Boolean, Oid::BOOL),
        ];
        fields
            .into_iter()
            .enumerate()
            .map(|(index, (name, kind, ty))| {
                let mut definition = ColumnDefinition::for_create(
                    catalog_types::change::FIRST_USER_COLUMN_ID + index as i64,
                    name.as_bytes().to_vec(),
                    kind,
                    0,
                    0,
                    false,
                );
                definition.sql_type = Some(ty.sql_type());
                Attribute::new(
                    self.seqrelid,
                    index + 1,
                    &VersionedColumn {
                        definition,
                        lifetime: ColumnLifetime {
                            added: 0,
                            dropped: None,
                        },
                    },
                )
            })
            .collect()
    }
}

impl Reader<'_> {
    /// An ordinary nextval default references a sequence without owning it.
    /// Serial and identity use automatic and internal column edges respectively.
    pub(crate) fn owned_sequences(self, owner: ObjectAddress) -> Result<Vec<Class>> {
        let mut sequences = Vec::new();
        for dep in self.incoming(owner)? {
            if dep.refobjsubid <= 0
                || dep.classid != Class::DEF.oid
                || dep.objsubid != 0
                || !matches!(dep.deptype.as_str(), "i" | "a")
            {
                continue;
            }
            let class = self.require::<Class>(dep.objid)?;
            if class.relkind == "S" {
                sequences.push(class);
            }
        }
        Ok(sequences)
    }

    pub(crate) fn identity(self, attr: &Attribute, kind: ColumnKind) -> Result<Identity> {
        if attr.attisdropped != 0
            || attr.attnotnull == 0
            || attr.atthasdef != 0
            || !attr.attgenerated.is_empty()
        {
            return Err(Error::InvalidCatalog);
        }
        // A partition inherits the identity flag. Only the topmost table
        // owns the sequence, even when the leaf is addressed directly.
        let mut owner = attr.attrelid;
        let mut number = attr.attnum;
        let mut visited = std::collections::BTreeSet::new();
        while self.require::<Class>(owner)?.relispartition != 0 {
            if !visited.insert(owner) {
                return Err(Error::InvalidCatalog);
            }
            owner = self.partition_link(owner)?.inhparent;
            number = self.attributes(owner)?.iter().find(|a| {
                a.attisdropped == 0 && a.attname == attr.attname && a.attidentity == attr.attidentity
            }).ok_or(Error::InvalidCatalog)?.attnum;
        }
        let column = ObjectAddress::column(owner, number)?;
        let mut edges = self
            .incoming(column)?
            .into_iter()
            .filter(|d| d.classid == Class::DEF.oid && d.objsubid == 0 && d.deptype == "i");
        let id = edges.next().ok_or(Error::InvalidCatalog)?.objid;
        let row = self.require::<Sequence>(id)?;
        let always = match attr.attidentity.as_str() {
            "a" => true,
            "d" => false,
            _ => return Err(Error::InvalidCatalog),
        };
        let identity = Identity {
            always,
            sequence: id,
            options: row.specification(),
        };
        if edges.next().is_some()
            || row.seqtypid != attr.atttypid
            || !identity.options.valid(kind)
            || row.seqcache != 1
        {
            return Err(Error::InvalidCatalog);
        }
        Ok(identity)
    }

    pub(crate) fn identity_sequence(self, identity: Identity) -> Result<SequenceCounter> {
        let class = self.require::<Class>(identity.sequence)?;
        if class.relkind != "S" {
            return Err(Error::InvalidCatalog);
        }
        Ok(SequenceCounter::new(
            class.relname.clone(),
            class.root(self.db)?,
            identity.options,
        ))
    }
}

impl DatabaseCatalog<'_> {
    /// Lock by OID before looking up the physical counter. RESTART can
    /// replace the root without changing the identity of the sequence.
    pub fn sequence(self, tx: &dyn catalog_storage::Edit, oid: Oid) -> Result<SequenceCounter> {
        self.lock_relation(tx, oid, catalog_storage::ObjectLockMode::RowExclusive, false)?;
        let snapshot = tx.view()?;
        let reader = self.local(snapshot.as_ref());
        let class = reader.get::<Class>(oid)?.ok_or(Error::TableNotFound)?;
        if class.relkind != "S" {
            return Err(Error::WrongObjectType);
        }
        let spec = reader.require::<Sequence>(oid)?.specification();
        Ok(SequenceCounter::new(
            class.relname.clone(),
            class.root(reader.db)?,
            spec,
        ))
    }
}

/// A sequence owns its own durable reservation counter. The table's physical
/// locator and its lifetime across rewrites are independent of this counter.
pub struct SequenceCounter {
    name: String,
    tablet: TabletId,
    options: SequenceOptions,
}

impl SequenceCounter {
    pub(crate) fn new(name: String, tablet: TabletId, options: SequenceOptions) -> Self {
        Self {
            name,
            tablet,
            options,
        }
    }

    pub fn next(&self, tx: &dyn catalog_storage::Edit) -> Result<i64> {
        let index = tx.reserve_row_ids(self.tablet, NonZeroU64::MIN)?
            .start
            - 1;
        self.value_at(index)
    }

    pub(crate) fn last_value(&self, allocated: u64) -> Result<Option<i64>> {
        let Some(index) = allocated.checked_sub(1) else { return Ok(None) };
        match self.value_at(index) {
            Ok(value) => Ok(Some(value)),
            Err(Error::SequenceLimit { .. }) => {
                // Failed reservations beyond the limit do not change last_value.
                let spec = self.options;
                let limit = if spec.increment > 0 { spec.max } else { spec.min };
                let distance = i128::from(limit) - i128::from(spec.first);
                Ok(Some(limit - (distance % i128::from(spec.increment)) as i64))
            }
            Err(e) => Err(e),
        }
    }

    pub(crate) fn value_at(&self, index: u64) -> Result<i64> {
        let spec = self.options;
        let step = i128::from(spec.increment);
        let first = i128::from(spec.first);
        let ascending = step > 0;
        let (low, high) = (i128::from(spec.min), i128::from(spec.max));
        let (reset, limit) = if ascending { (low, high) } else { (high, low) };
        let initial = (limit - first) / step + 1;
        let n = i128::from(index);
        let value = if n < initial {
            first + n * step
        } else if spec.cycle {
            let length = (limit - reset) / step + 1;
            reset + ((n - initial) % length) * step
        } else {
            return Err(Error::SequenceLimit {
                name: self.name.clone(),
                bound: if ascending { "maximum" } else { "minimum" },
                limit: limit as i64,
            });
        };
        Ok(value.try_into()?)
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        self.name.capacity()
    }
}
