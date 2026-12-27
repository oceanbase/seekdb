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
use catalog_storage::{Edit, SequenceKey, SequenceLog, SequencePosition};
use catalog_types::column_history::{ColumnDefinition, ColumnKind, Identity, SequenceOptions};
use catalog_types::native_table::{ColumnLifetime, VersionedColumn};
use sql_types::{postgres::Oid, IntegerWidth};
use values::ScalarValue;

// PostgreSQL reserves at most 32 steps beyond the session cache in WAL.
// The cache itself never crosses the sequence's cycle boundary.
const PRELOG_STEPS: u8 = 32;

pub const SEQUENCE_FIELDS: &[(&str, Oid, bool)] = &[
    ("last_value", Oid::INT8, false),
    ("log_cnt", Oid::INT8, false),
    ("is_called", Oid::BOOL, false),
];

impl Class {
    /// Sequence generations share the database's non-transactional OID
    /// allocator. A rolled-back restart must never resurrect a cached range.
    pub(crate) fn sequence_key(&self, db: DatabaseId) -> Result<SequenceKey> {
        if self.relkind != "S" || self.relfilenode.0 != 0 || self._generation < i64::from(FIRST) {
            return Err(Error::InvalidCatalog);
        }
        Ok(SequenceKey {
            database: db.0,
            oid: self.oid.0,
            generation: self._generation.try_into()?,
        })
    }
}

impl Sequence {
    pub(crate) fn specification(&self) -> SequenceOptions {
        SequenceOptions {
            start: self.seqstart,
            first: self._first,
            increment: self.seqincrement,
            min: self.seqmin,
            max: self.seqmax,
            cycle: self.seqcycle != 0,
            cache: self.seqcache,
        }
    }

    pub(crate) fn accepts_position(&self, position: SequencePosition) -> bool {
        // Neither a reservation nor its WAL extension can straddle a cycle.
        let end = i128::from(position.value)
            + i128::from(position.log_cnt) * i128::from(self.seqincrement);
        position.log_cnt <= PRELOG_STEPS
            && (position.called || position.log_cnt == 0)
            && (self.seqmin..=self.seqmax).contains(&position.value)
            && (i128::from(self.seqmin)..=i128::from(self.seqmax)).contains(&end)
    }

    pub(crate) fn attributes(&self) -> Result<Vec<Attribute>> {
        SEQUENCE_FIELDS.iter().copied().enumerate()
            .map(|(index, (name, ty, nullable))| {
                let kind = match ty {
                    Oid::INT8 => ColumnKind::Signed(IntegerWidth::I64),
                    Oid::BOOL => ColumnKind::Boolean,
                    _ => return Err(Error::InvalidCatalog),
                };
                let mut definition = ColumnDefinition::for_create(
                    // Virtual scans and stored query references use attribute
                    // numbers. Sequence rows have no physical column IDs.
                    index as i64 + 1,
                    name.as_bytes().to_vec(),
                    kind,
                    0,
                    0,
                    nullable,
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
        self.owned_sequences_through(owner, i64::MAX)
    }

    pub(crate) fn owned_sequences_through(
        self,
        owner: ObjectAddress,
        last_attribute: i64,
    ) -> Result<Vec<Class>> {
        let mut sequences = Vec::new();
        for dep in self.incoming(owner)? {
            if dep.refobjsubid <= 0
                || dep.refobjsubid > last_attribute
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
            requested_name: None,
            sequence: id,
            options: row.specification(),
        };
        if edges.next().is_some()
            || row.seqtypid != attr.atttypid
            || !identity.options.valid(kind)
        {
            return Err(Error::InvalidCatalog);
        }
        Ok(identity)
    }

    pub(crate) fn identity_sequence(self, identity: &Identity) -> Result<SequenceCounter> {
        let class = self.require::<Class>(identity.sequence)?;
        if class.relkind != "S" {
            return Err(Error::InvalidCatalog);
        }
        Ok(SequenceCounter::new(
            class.sequence_key(self.db)?, class.relname,
            identity.options, class.relpersistence == "t",
        ))
    }
}

impl DatabaseCatalog<'_> {
    /// Read the current generation after waiting for concurrent RESTART or DROP.
    pub fn sequence_data(
        self, tx: &dyn Edit, oid: Oid, role: Oid, path: SearchPath<'_>,
    ) -> Result<Vec<ScalarValue>> {
        if oid == Oid::INVALID {
            return Ok(vec![ScalarValue::NULL; 3]);
        }
        self.lock_relation(tx, oid, catalog_storage::ObjectLockMode::AccessShare, false)?;
        let snapshot = tx.view()?;
        self.resolver(snapshot.as_ref()).with_search_path(path).sequence_data(oid, role, tx)
    }

    /// Lock by OID before looking up the counter. RESTART can
    /// replace the generation without changing the identity of the sequence.
    pub fn sequence(
        self, tx: &dyn catalog_storage::Edit, oid: Oid, actor: Oid, access: SequenceAccess,
    ) -> Result<SequenceCounter> {
        use catalog_storage::ObjectLockMode;
        // AccessShare excludes generation changes. Read-only transactions
        // may advance their own temp sequence, using a separate WAL commit.
        let mode = if tx.is_read_only() { ObjectLockMode::AccessShare } else { ObjectLockMode::RowExclusive };
        self.lock_relation(tx, oid, mode, false)?;
        let snapshot = tx.view()?;
        let reader = self.local(snapshot.as_ref());
        let class = reader.get::<Class>(oid)?.ok_or(Error::TableNotFound)?;
        if class.relkind != "S" {
            return Err(Error::WrongObjectType);
        }
        reader.check_sequence(&class, actor, access)?;
        let spec = reader.require::<Sequence>(oid)?.specification();
        Ok(SequenceCounter::new(
            class.sequence_key(reader.db)?, class.relname,
            spec, class.relpersistence == "t",
        ))
    }
}

/// Immutable definition of a locked sequence. Its current generation
/// identifies the counter shared across statements and sessions.
pub struct SequenceCounter {
    key: SequenceKey,
    name: String,
    options: SequenceOptions,
    temporary: bool,
}

impl SequenceCounter {
    pub(crate) fn new(
        key: SequenceKey, name: String, options: SequenceOptions, temporary: bool,
    ) -> Self {
        Self { key, name, options, temporary }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn is_temporary(&self) -> bool {
        self.temporary
    }

    pub fn next(&self, tx: &dyn Edit) -> Result<i64> {
        Ok(self.reserve(tx, 1)?.current)
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        self.name.capacity()
    }

    /// Retry from the latest position if another caller reserved or reset
    /// the sequence. Only a successful publication consumes a value.
    fn update<T>(
        &self,
        tx: &dyn Edit,
        compute: impl Fn(SequencePosition) -> Result<(SequencePosition, SequenceLog, T)>,
    ) -> Result<T> {
        loop {
            let old = tx.allocation_position(self.key)?.ok_or(Error::InvalidCatalog)?;
            let (mut next, log, result) = compute(old)?;
            next.revision = old.revision.checked_add(1).ok_or(Error::IdExhausted)?;
            if tx.update_sequence(self.key, next, log)? {
                return Ok(result);
            }
        }
    }

    fn reserve(&self, tx: &dyn Edit, count: i64) -> Result<Reservation> {
        let spec = self.options;
        let (reset, limit, bound) = if spec.increment > 0 {
            (spec.min, spec.max, "maximum")
        } else {
            (spec.max, spec.min, "minimum")
        };
        self.update(tx, |old| {
            let current = if old.called {
                match old.value.checked_add(spec.increment) {
                    Some(value) if (spec.min..=spec.max).contains(&value) => value,
                    _ if spec.cycle => reset,
                    _ => return Err(Error::SequenceLimit { name: self.name.clone(), bound, limit }),
                }
            } else {
                old.value
            };
            // A single cache range never straddles a cycle boundary.
            let step = i128::from(spec.increment);
            let available = (i128::from(limit) - i128::from(current)) / step;
            let remaining = available.min(i128::from(count) - 1);
            let last = i64::try_from(i128::from(current) + remaining * step)?;
            let mut next = SequencePosition::initial(last, true);
            let log = if old.called && count <= i64::from(old.log_cnt) {
                next.log_cnt = old.log_cnt - u8::try_from(count)?;
                SequenceLog::Covered
            } else {
                next.log_cnt = u8::try_from((available - remaining).min(i128::from(PRELOG_STEPS)))?;
                let end = i128::from(last) + i128::from(next.log_cnt) * step;
                SequenceLog::ReserveThrough(i64::try_from(end)?)
            };
            Ok((next, log, Reservation {
                key: self.key, current, remaining: u64::try_from(remaining)?,
            }))
        })
    }
}

/// Returned values are session-local and survive rollback. Unused reservations
/// are tied to the counter generation, so a restart invalidates them immediately.
#[derive(Default)]
pub struct SequenceSession {
    entries: std::collections::BTreeMap<Oid, Reservation>,
    last: Option<Oid>,
}

struct Reservation {
    key: SequenceKey,
    current: i64,
    remaining: u64,
}

impl SequenceSession {
    pub fn last(&self) -> Option<Oid> {
        self.last
    }

    pub fn current(&self, oid: Oid) -> Option<i64> {
        self.entries.get(&oid).map(|entry| entry.current)
    }

    pub fn next(&mut self, counter: &SequenceCounter, tx: &dyn Edit) -> Result<i64> {
        let oid = Oid(counter.key.oid);
        if let Some(entry) = self.entries.get_mut(&oid) {
            if entry.key == counter.key && entry.remaining > 0 {
                entry.current = entry.current.checked_add(counter.options.increment).ok_or(Error::InvalidCatalog)?;
                entry.remaining -= 1;
                self.last = Some(oid);
                return Ok(entry.current);
            }
        }
        let reservation = counter.reserve(tx, counter.options.cache)?;
        let current = reservation.current;
        self.entries.insert(oid, reservation);
        self.last = Some(oid);
        Ok(current)
    }

    pub fn set(&mut self, counter: &SequenceCounter, tx: &dyn Edit, value: i64, called: bool) -> Result<()> {
        let oid = Oid(counter.key.oid);
        let SequenceOptions { min, max, .. } = counter.options;
        if !(min..=max).contains(&value) {
            return Err(Error::SequenceValue { name: counter.name.clone(), value, min, max });
        }
        counter.update(tx, |_| Ok((
            SequencePosition::initial(value, called), SequenceLog::ReserveThrough(value), (),
        )))?;
        // setval never changes which sequence lastval refers to. Only this
        // session's unused values are discarded, even for is_called=false.
        if called {
            self.entries.insert(oid, Reservation { key: counter.key, current: value, remaining: 0 });
        } else if let Some(entry) = self.entries.get_mut(&oid) {
            entry.remaining = 0;
        }
        Ok(())
    }
}
