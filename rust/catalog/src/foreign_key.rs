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
use values::ScalarValue;

#[derive(Debug)]
pub enum ReferenceFailure {
    PartialNull,
    Removal {
        partition: String,
        key: Option<Vec<(String, Option<Oid>, ScalarValue)>>,
    },
    Missing {
        parent: String,
        // Omit restricted values before the error leaves the checker.
        key: Option<Vec<(String, Option<Oid>, ScalarValue)>>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReferenceAction {
    NoAction,
    Restrict,
    Cascade,
    SetNull,
    SetDefault,
}

// A crash must never discard a referenced row while the referencing row survives.
pub(crate) fn persistence_error(child: &str, parent: &str) -> Option<&'static str> {
    match (child, parent) {
        ("p", "p") | ("u", "u" | "p") | ("t", "t") => None,
        ("p", _) => Some("constraints on permanent tables may reference only permanent tables"),
        ("u", _) => Some("constraints on unlogged tables may reference only permanent or unlogged tables"),
        _ => Some("constraints on temporary tables may reference only temporary tables"),
    }
}

impl ReferenceAction {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::NoAction => "a",
            Self::Restrict => "r",
            Self::Cascade => "c",
            Self::SetNull => "n",
            Self::SetDefault => "d",
        }
    }

    pub(crate) fn decode(value: &str) -> Result<Self> {
        match value {
            "a" => Ok(Self::NoAction),
            "r" => Ok(Self::Restrict),
            "c" => Ok(Self::Cascade),
            "n" => Ok(Self::SetNull),
            "d" => Ok(Self::SetDefault),
            _ => Err(Error::InvalidCatalog),
        }
    }
}

pub use catalog_types::change::ConstraintTiming;

pub struct ForeignKeySpec<'a> {
    pub timing: ConstraintTiming,
    pub state: crate::CheckState,
    pub name: Option<&'a str>,
    pub columns: Vec<String>,
    pub referenced: TableName<'a>,
    pub referenced_columns: Vec<&'a str>,
    pub delete_columns: Vec<&'a str>,
    pub match_full: bool,
    pub update: ReferenceAction,
    pub delete: ReferenceAction,
}

#[derive(Clone)]
pub struct ForeignKey {
    pub timing: ConstraintTiming,
    pub oid: Oid,
    pub index: Option<Oid>,
    pub name: String,
    pub child: Oid,
    pub parent: Oid,
    pub columns: Vec<u64>,
    pub referenced: Vec<u64>,
    /// Referencing field and conversion routine, resolved on each open.
    pub casts: Vec<(usize, Oid)>,
    pub delete_columns: Option<Vec<u64>>,
    pub match_full: bool,
    pub update: ReferenceAction,
    pub delete: ReferenceAction,
}

pub(crate) fn numbers(values: &str) -> Result<Vec<i64>> {
    let values = values
        .strip_prefix('{')
        .and_then(|v| v.strip_suffix('}'))
        .ok_or(Error::InvalidCatalog)?;
    values
        .split(',')
        .map(|n| {
            n.parse::<i64>()
                .ok()
                .filter(|n| *n > 0 && *n <= i16::MAX as i64)
                .ok_or(Error::InvalidCatalog)
        })
        .collect()
}

const CHECK_INSERT: Oid = Oid(1644);
const CHECK_UPDATE: Oid = Oid(1645);

/// A self-reference can have two distinct UPDATE triggers. Keep each
/// check and action independently selectable through pg_trigger.
#[derive(Default, Clone)]
pub struct ReferenceEvents {
    pub check_insert: Option<std::sync::Arc<str>>,
    pub check_update: Option<std::sync::Arc<str>>,
    pub on_delete: Option<std::sync::Arc<str>>,
    pub on_update: Option<std::sync::Arc<str>>,
}

impl Constraint {
    pub(crate) fn foreign_triggers(&self, owner: Option<&Constraint>) -> Result<impl ExactSizeIterator<Item = ReferenceTrigger>> {
        let action = |code: &str, update: bool| -> Result<ReferenceTrigger> {
            let rule = ReferenceAction::decode(code)?;
            let pair = match rule {
                ReferenceAction::Cascade => (1646, 1647),
                ReferenceAction::Restrict => (1648, 1649),
                ReferenceAction::SetNull => (1650, 1651),
                ReferenceAction::SetDefault => (1652, 1653),
                ReferenceAction::NoAction => (1654, 1655),
            };
            Ok(ReferenceTrigger {
                check: false,
                function: Oid(if update { pair.1 } else { pair.0 }),
                event: if update { 17 } else { 9 },
                may_defer: rule == ReferenceAction::NoAction,
            })
        };
        let (skip, count) = match owner {
            None => (0, 4),
            Some(parent) if parent.conrelid != self.conrelid => (2, 2),
            Some(_) => (0, 2),
        };
        Ok([
            action(&self.confdeltype, false)?,
            action(&self.confupdtype, true)?,
            ReferenceTrigger { check: true, function: CHECK_INSERT, event: 5, may_defer: true },
            ReferenceTrigger { check: true, function: CHECK_UPDATE, event: 17, may_defer: true },
        ].into_iter().skip(skip).take(if self.conenforced != 0 { count } else { 0 }))
    }

    pub(crate) fn foreign_dependencies(&self) -> Result<Vec<DependencyEdge>> {
        let dependent = ObjectAddress::constraint(self.oid);
        let mut edges = vec![DependencyEdge {
            dependent,
            referenced: ObjectAddress::relation(self.conindid),
            kind: DependencyKind::Normal,
        }];
        for (rel, keys, kind) in [
            (self.conrelid, self.conkey.as_str(), DependencyKind::Auto),
            (
                self.confrelid,
                self.confkey.as_deref().ok_or(Error::InvalidCatalog)?,
                DependencyKind::Normal,
            ),
        ] {
            for num in numbers(keys)? {
                edges.push(DependencyEdge {
                    dependent,
                    referenced: ObjectAddress::column(rel, num)?,
                    kind,
                });
            }
        }
        Ok(edges)
    }
}

/// An AFTER ROW check belongs to the child, an action to the referenced
/// relation. PostgreSQL orders actions before checks on self references.
pub(crate) struct ReferenceTrigger {
    pub(crate) check: bool,
    pub function: Oid,
    event: i64,
    may_defer: bool,
}

impl ReferenceTrigger {
    pub fn row(&self, c: &Constraint, oid: Oid) -> Trigger {
        let (rel, other, name) = if self.check {
            (c.conrelid, c.confrelid, "c")
        } else {
            (c.confrelid, c.conrelid, "a")
        };
        Trigger {
            oid,
            tgrelid: rel,
            tgparentid: Oid::INVALID,
            tgname: format!("RI_ConstraintTrigger_{name}_{oid}"),
            tgfoid: self.function,
            tgtype: self.event,
            tgenabled: "O".into(),
            tgisinternal: 1,
            tgconstrrelid: other,
            tgconstrindid: c.conindid,
            tgconstraint: c.oid,
            tgdeferrable: if self.may_defer { c.condeferrable } else { 0 },
            tginitdeferred: if self.may_defer { c.condeferred } else { 0 },
            tgnargs: 0,
            tgattr: String::new(),
            tgargs: Vec::new(),
            tgqual: None,
            tgoldtable: None,
            tgnewtable: None,
        }
    }
}

impl Reader<'_> {
    /// Each partition owns a distinct check or action constraint. Only
    /// triggers for the same RI function belong to the same branch.
    pub(crate) fn foreign_trigger_parent(self, constraint: Oid, function: Oid) -> Result<Oid> {
        if constraint == Oid::INVALID { return Ok(Oid::INVALID); }
        self.children::<Trigger>(Oid(2699), constraint)?.into_iter()
            .find(|t| t.tgfoid == function && t.tgisinternal != 0)
            .map(|t| t.oid).ok_or(Error::InvalidCatalog)
    }

    pub(crate) fn implicit_reference_cast(self, source: Oid, target: Oid) -> Result<Option<Oid>> {
        if source == target || (source.is_builtin() && target.is_builtin()) { return Ok(None); }
        Ok(self.cast_by_types(source, target)?.filter(|cast|
            cast.castcontext == sql_types::postgres::routines::Coercion::Implicit
                && cast.castfunc >= Oid(FIRST)).map(|cast| cast.castfunc))
    }

    pub(crate) fn foreign_key(self, c: &Constraint) -> Result<ForeignKey> {
        let cols = |rel: Oid, keys: &str| -> Result<Vec<u64>> {
            numbers(keys)?
                .into_iter()
                .map(|n| {
                    let attr = self.require::<Attribute>((i64::from(rel) << 16) | n)?;
                    if attr.attisdropped != 0 {
                        return Err(Error::InvalidCatalog);
                    }
                    Ok(attr._id.try_into()?)
                })
                .collect()
        };
        let columns = cols(c.conrelid, &c.conkey)?;
        let referenced = cols(
            c.confrelid,
            c.confkey.as_deref().ok_or(Error::InvalidCatalog)?,
        )?;
        if columns.len() != referenced.len() || !matches!(c.confmatchtype.as_str(), "s" | "f") {
            return Err(Error::InvalidCatalog);
        }
        let mut casts = Vec::new();
        let parent = numbers(c.confkey.as_deref().ok_or(Error::InvalidCatalog)?)?;
        for (i, (a, b)) in numbers(&c.conkey)?.into_iter().zip(parent).enumerate() {
            let source = self.require::<Attribute>((i64::from(c.conrelid) << 16) | a)?;
            let target = self.require::<Attribute>((i64::from(c.confrelid) << 16) | b)?;
            if let Some(function) = self.implicit_reference_cast(source.atttypid, target.atttypid)? {
                casts.push((i, function));
            }
        }
        Ok(ForeignKey {
            casts,
            timing: match (c.condeferrable, c.condeferred) {
                (0, 0) => ConstraintTiming::Immediate,
                (1, 0) => ConstraintTiming::Deferrable,
                (1, 1) => ConstraintTiming::Deferred,
                _ => return Err(Error::InvalidCatalog),
            },
            index: (!self.clustered_index(c.conindid)?)
                .then_some(c.conindid),
            oid: c.oid,
            name: c.conname.clone(),
            child: c.conrelid,
            parent: c.confrelid,
            columns,
            referenced,
            delete_columns: c.confdelsetcols.as_deref().map(|s| cols(c.conrelid, s)).transpose()?,
            match_full: c.confmatchtype == "f",
            update: ReferenceAction::decode(&c.confupdtype)?,
            delete: ReferenceAction::decode(&c.confdeltype)?,
        })
    }
}

impl DatabaseCatalog<'_> {
    pub fn foreign_key_by_oid(&self, snapshot: &dyn catalog_storage::View, id: Oid) -> Result<Option<ForeignKey>> {
        let reader = self.reader(snapshot);
        reader.get::<Constraint>(id)?.filter(|row| row.conenforced != 0).map(|row| reader.foreign_key(&row)).transpose()
    }

    pub fn foreign_keys(&self, snapshot: &dyn catalog_storage::View, oid: Oid) -> Result<Vec<ForeignKey>> {
        let r = self.reader(snapshot);
        let mut result = Vec::new();
        // DDL and constraint selection work on the logical root keys.
        for c in r.children::<Constraint>(Oid(2665), oid)? {
            if c.contype == "f" && c.conparentid == Oid::INVALID && c.conenforced != 0 {
                result.push(r.foreign_key(&c)?);
            }
        }
        for c in r.children::<Constraint>(Oid(5003), oid)? {
            if c.conrelid != oid && c.conparentid == Oid::INVALID && c.conenforced != 0 {
                result.push(r.foreign_key(&c)?);
            }
        }
        Ok(result)
    }

    /// A partition's own trigger determines the firing mode and order.
    /// Keep the logical root key for SET CONSTRAINTS and for identifying
    /// the referenced rows across all branches of the partition tree.
    pub fn foreign_key_events(
        &self, snapshot: &dyn catalog_storage::View, oid: Oid, replica: bool,
    ) -> Result<Vec<(ForeignKey, ReferenceEvents)>> {
        let reader = self.reader(snapshot);
        let mut events = std::collections::BTreeMap::<Oid, ReferenceEvents>::new();
        for trigger in reader.children::<Trigger>(Oid(2701), oid)? {
            if trigger.tgisinternal == 0 || trigger.tgfoid == Trigger::UNIQUE_RECHECK { continue; }
            let mode = sql_types::postgres::TriggerMode::from_code(&trigger.tgenabled)
                .ok_or(Error::InvalidCatalog)?;
            if !mode.enabled(replica) { continue; }
            let enabled = events.entry(trigger.tgconstraint).or_default();
            match trigger.tgfoid {
                CHECK_INSERT => enabled.check_insert = Some(trigger.tgname.into()),
                CHECK_UPDATE => enabled.check_update = Some(trigger.tgname.into()),
                _ if trigger.tgtype & crate::TriggerEvent::Delete as i64 != 0 => enabled.on_delete = Some(trigger.tgname.into()),
                _ if trigger.tgtype & crate::TriggerEvent::Update as i64 != 0 => enabled.on_update = Some(trigger.tgname.into()),
                _ => return Err(Error::InvalidCatalog),
            }
        }
        events.into_iter().map(|(oid, enabled)| {
            let mut key = reader.require::<Constraint>(oid)?;
            while key.conparentid != Oid::INVALID {
                key = reader.require::<Constraint>(key.conparentid)?;
            }
            Ok((reader.foreign_key(&key)?, enabled))
        }).collect()
    }

    /// Include clustered indexes, whose storage is the table's base tablet
    /// and which therefore need no secondary IndexDescriptor.
    pub fn validation_relation(
        &self,
        tx: &dyn catalog_storage::Edit,
        snapshot: &dyn catalog_storage::View,
        id: Oid,
    ) -> Result<Relation> {
        for index in self.reader(snapshot).children::<IndexEntry>(Oid(2678), id)? {
            if index.indisvalid != 0 {
                self.lock_relation(tx, index.indexrelid, catalog_storage::ObjectLockMode::AccessShare, false)?;
            }
        }
        self.key_relation(snapshot, id)
    }

    /// Find the check actually executed on a leaf, retaining local names
    /// and column mappings when ATTACH reused a pre-existing constraint.
    pub fn leaf_check(
        &self, snapshot: &dyn catalog_storage::View, root: &ForeignKey, leaf: Oid,
    ) -> Result<ForeignKey> {
        self.foreign_branch(snapshot, root, leaf, false)
    }

    pub fn foreign_branch(
        &self, snapshot: &dyn catalog_storage::View, root: &ForeignKey, leaf: Oid, action: bool,
    ) -> Result<ForeignKey> {
        let (table, index) = if action { (root.parent, Oid(5003)) } else { (root.child, Oid(2665)) };
        if table == leaf { return Ok(root.clone()); }
        let read = self.reader(snapshot);
        for check in read.children::<Constraint>(index, leaf)? {
            if check.contype != "f" { continue; }
            let mut owner = check.conparentid;
            while owner != Oid::INVALID {
                if owner == root.oid { return read.foreign_key(&check); }
                owner = read.require::<Constraint>(owner)?.conparentid;
            }
        }
        Err(Error::InvalidCatalog)
    }

    pub fn key_relation(&self, snapshot: &dyn catalog_storage::View, id: Oid) -> Result<Relation> {
        let r = self.reader(snapshot);
        let class = r.require::<Class>(id)?;
        let ns = r.require::<Namespace>(class.relnamespace)?;
        let relation = if class.relkind == "p" {
            r.open_parent(&class, None)?
        } else {
            r.cached_relation(&class, || r.open(&class))?
        };
        Ok(relation.in_schema(&ns.nspname))
    }

    /// A bulk validation can read both keys as the DDL role. Otherwise
    /// the RI trigger probes as the parent owner with FOR KEY SHARE.
    pub fn authorize_reference(
        &self, snapshot: &dyn catalog_storage::View, key: &ForeignKey, validation: Option<Oid>,
    ) -> Result<()> {
        use sql_types::postgres::acl::Privileges;
        let reader = self.reader(snapshot);
        let parent = reader.require::<Class>(key.parent)?;
        if let Some(actor) = validation {
            let readable = |table: &Class, columns: &[u64]| -> Result<bool> {
                match reader.column_access(table, actor, Privileges::SELECT, true) {
                    Ok(None) => Ok(true),
                    Ok(Some(access)) => Ok(columns.iter().all(|&id| access.allows(id, Privileges::SELECT))),
                    Err(Error::RelationPermission(..)) => Ok(false),
                    Err(e) => Err(e),
                }
            };
            if parent.relrowsecurity == 0 && readable(&parent, &key.referenced)? && readable(&reader.require::<Class>(key.child)?, &key.columns)? {
                return Ok(());
            }
        }
        let equality = self.reference_equalities(snapshot, key)?;
        for &(_, oid) in key.casts.iter().chain(&equality) {
            let function = reader.require::<Proc>(oid)?;
            if function.proacl.is_some() && !reader.has_acl(&function, parent.relowner, Privileges::EXECUTE, Default::default())? {
                if !key.casts.is_empty() || parent.relkind == "p" {
                    return Err(Error::ReferencePermission(function.proname, self.reference_query(snapshot, key)?));
                }
                return Err(Error::RelationPermission("function", function.proname));
            }
        }
        if let Some(access) = reader.column_access(&parent, parent.relowner, Privileges::UPDATE, true)? {
            for &id in &key.referenced {
                access.require_select(Some(id))?;
            }
        }
        Ok(())
    }

    /// Reconstruct the parameterized lookup for error context. Parameters
    /// appear in REFERENCES order and never include user values.
    pub fn reference_query(&self, snapshot: &dyn catalog_storage::View, key: &ForeignKey) -> Result<String> {
        let read = self.reader(snapshot);
        let parent = read.require::<Class>(key.parent)?;
        let ns = read.require::<Namespace>(parent.relnamespace)?;
        let quoted = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
        let only = if parent.relkind == "p" { "" } else { "ONLY " };
        let mut predicates = Vec::new();
        let cols = read.attributes(parent.oid)?;
        let index = key.index.map(|id| read.require::<IndexEntry>(id)).transpose()?;
        for (i, &id) in key.referenced.iter().enumerate() {
            let attr = cols.iter().find(|a| a._id as u64 == id).ok_or(Error::InvalidCatalog)?;
            let mut operator = "pg_catalog.=".to_owned();
            if let Some(index) = &index {
                let class = index.indkey.split_whitespace().zip(index.indclass.split_whitespace())
                    .find(|(num, _)| num.parse::<i64>().ok() == Some(attr.attnum))
                    .and_then(|(_, id)| id.parse().ok()).map(Oid).ok_or(Error::InvalidCatalog)?;
                if class >= Oid(FIRST) {
                    let class = read.require::<OperatorClass>(class)?;
                    let op = read.require::<Operator>(class.operator(read, 3)?.amopopr)?;
                    let schema = read.require::<Namespace>(op.oprnamespace)?;
                    operator = format!("{}.{}", schema.nspname, op.oprname);
                }
            }
            let mut param = format!("${}", i + 1);
            if key.casts.iter().any(|&(slot, _)| slot == i) {
                let ty = read.require::<TypeDefinition>(attr.atttypid)?;
                let schema = read.require::<Namespace>(ty.typnamespace)?;
                param.push_str(&format!("::{}.{}", schema.nspname, ty.typname));
            }
            predicates.push(format!("{} OPERATOR({operator}) {param}", quoted(&attr.attname)));
        }
        Ok(format!(r#"SQL statement "SELECT 1 FROM {only}{}.{} x WHERE {} FOR KEY SHARE OF x""#,
            quoted(&ns.nspname), quoted(&parent.relname), predicates.join(" AND ")))
    }

    /// Map each non-native equality member back to REFERENCES order.
    /// The physical key encoder still follows the class comparison support
    /// function, so this predicate is evaluated only on index candidates.
    pub fn reference_equalities(&self, snapshot: &dyn catalog_storage::View, key: &ForeignKey) -> Result<Vec<(usize, Oid)>> {
        let Some(index) = key.index else { return Ok(Vec::new()) };
        let reader = self.reader(snapshot);
        let entry = reader.require::<IndexEntry>(index)?;
        let mut operators = Vec::new();
        for (num, class) in entry.indkey.split_whitespace().zip(entry.indclass.split_whitespace()) {
            let id = Oid(class.parse().map_err(|_| Error::InvalidCatalog)?);
            if id < Oid(FIRST) { continue; }
            let class = reader.require::<OperatorClass>(id)?;
            let op = reader.require::<Operator>(class.operator(reader, 3)?.amopopr)?;
            if op.oprcode < Oid(FIRST) { continue; }
            let number = num.parse::<i64>().map_err(|_| Error::InvalidCatalog)?;
            let attr = reader.require::<Attribute>((i64::from(key.parent) << 16) | number)?;
            let slot = key.referenced.iter().position(|&id| id == attr._id as u64).ok_or(Error::InvalidCatalog)?;
            operators.push((slot, op.oprcode));
        }
        Ok(operators)
    }

    /// Bind a logical referenced index once per statement. Each probe
    /// retains its base write target so row locks follow the matched leaf.
    pub fn reference_probes(
        &self,
        snapshot: &dyn catalog_storage::View,
        key: &ForeignKey,
        parent: &Relation,
    ) -> error::Result<Vec<(storage_row::WriteTarget, row_store::UniqueProbe)>> {
        let reader = self.reader(snapshot);
        let mut probes = Vec::new();
        for leaf in parent.leaves() {
            let probe = if parent.is_partitioned() {
                let root = key.index.ok_or(Error::InvalidCatalog)?;
                let mut attached = None;
                for entry in reader.children::<IndexEntry>(Oid(2678), leaf.oid())? {
                    let class = reader.require::<Class>(entry.indexrelid)?;
                    if reader.partition_parents(&class)?.iter().any(|c| c.oid == root) {
                        attached = Some((entry, class));
                        break;
                    }
                }
                let (entry, class) = attached.ok_or(Error::InvalidCatalog)?;
                let index = if entry.is_clustered_key(&class) {
                    None
                } else {
                    Some(leaf.index_target(class.oid)?)
                };
                leaf.leaf()?.unique_probe(index, &leaf.leaf_ids(&key.referenced)?)?
            } else {
                key.probe(leaf)?
            };
            probes.push((leaf.leaf()?.base, probe));
        }
        Ok(probes)
    }
}

impl ForeignKey {
    pub fn needs_probe(&self, values: &[ScalarValue], schema: &std::sync::Arc<str>, table: &str) -> Result<bool> {
        let nulls = values.iter().filter(|v| v.is_null()).count();
        if self.match_full && nulls != 0 && nulls != values.len() {
            return Err(Error::MissingReference {
                schema: schema.clone(), table: table.into(), constraint: self.name.clone(),
                reason: Box::new(ReferenceFailure::PartialNull),
            });
        }
        Ok(nulls == 0)
    }

    fn key_field(
        column: &catalog_types::Column, value: ScalarValue,
    ) -> (String, Option<Oid>, ScalarValue) {
        let ty = column.column_type.sql_type.base_type();
        let (kind, value) = if let Ok(label) = value.view(ty).and_then(|v| v.named_enum_label()) {
            (Some(Oid::TEXT), ScalarValue::binary(label.as_bytes().into()))
        } else if ty.is_composite() {
            (Some(Oid::TEXT), value)
        } else {
            (ty.builtin(), value)
        };
        (String::from_utf8_lossy(&column.name).into_owned(), kind, value)
    }

    pub fn removal_error(
        &self, child: &Relation, parent: &Relation, values: Vec<ScalarValue>, disclose: bool,
    ) -> Result<Error> {
        let slots = self.slots(parent, true)?;
        let key = disclose.then(|| {
            slots.iter().zip(values).map(|(&slot, value)| {
                let column = &parent.codec().columns()[slot];
                Self::key_field(column, value)
            }).collect()
        });
        Ok(Error::MissingReference {
            schema: child.schema_name.clone(), table: child.name.clone(), constraint: self.name.clone(),
            reason: Box::new(ReferenceFailure::Removal { partition: parent.name.clone(), key }),
        })
    }

    pub fn missing_reference(
        &self,
        child: &Relation,
        parent: &Relation,
        slots: &[usize],
        values: Vec<ScalarValue>,
        disclose: bool,
    ) -> Error {
        let key = disclose.then(|| {
            slots.iter().zip(values).map(|(&slot, value)| {
                let column = &child.codec().columns()[slot];
                Self::key_field(column, value)
            }).collect()
        });
        Error::MissingReference {
            schema: child.schema_name.clone(), table: child.name.clone(), constraint: self.name.clone(),
            reason: Box::new(ReferenceFailure::Missing { parent: parent.name.clone(), key }),
        }
    }

    pub fn slots(&self, relation: &Relation, referenced: bool) -> Result<Vec<usize>> {
        let ids = if referenced {
            &self.referenced
        } else {
            &self.columns
        };
        ids.iter()
            .map(|id| {
                relation
                    .codec()
                    .columns()
                    .iter()
                    .position(|c| c.id == *id)
                    .ok_or(Error::InvalidCatalog)
            })
            .collect()
    }

    pub fn probe(&self, parent: &Relation) -> error::Result<row_store::UniqueProbe> {
        let index = self.index.map(|id| parent.index_target(id)).transpose()?;
        Ok(parent.leaf()?.unique_probe(index, &self.referenced)?)
    }
}
