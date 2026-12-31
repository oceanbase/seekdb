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

use crate::records::{Class, Record};
use crate::storage::Reader;
use crate::{Check, Error, Oid, RelationVersion, Result, Table};
use row_store::{IndexEncoding, IndexTarget, LeafStorage, RowCodec};
use sql_types::SqlType;
use std::{num::NonZeroU64, sync::Arc};
use storage_row::TabletId;

#[derive(Clone)]
pub struct Index {
    pub timing: crate::ConstraintTiming,
    pub access: crate::IndexAccess,
    pub exclusion: bool,
    pub primary: bool,
    pub predicate: Option<Box<query::Expr>>,
    pub parts: Vec<crate::IndexPart>,
    pub oid: Oid,
    /// Bootstrap indexes use the record codec's physical key format.
    /// User index encoding is derived from the current row layout.
    pub catalog_encoding: Option<IndexEncoding>,
    /// Physical secondary indexes accept writes from registration onward.
    /// Only validation makes them eligible for planning and inference.
    pub valid: bool,
    pub tablet: TabletId,
    pub column: u64,
    pub name: Vec<u8>,
    pub unique: bool,
    pub nulls_not_distinct: bool,
}

impl Index {
    /// A SECURITY DEFINER function stored by an earlier version can require
    /// its owner's session. No standalone evaluator can compute such keys.
    pub(crate) fn uses_owner_function(&self) -> bool {
        let owner_function = |expr: &query::Expr| expr.owner_function().is_some();
        self.predicate.as_deref().is_some_and(owner_function)
            || self.parts.iter().any(|part| matches!(part, crate::IndexPart::Expression(expr, _)
                if owner_function(&expr.value)))
    }

    /// The existing keys of such an index were computed as each writer.
    /// Deletes ignore its old keys, new keys fail, and neither plans nor
    /// conflict inference use it.
    pub(crate) fn readable(&self) -> bool {
        self.valid && !self.uses_owner_function()
    }
}

/// Immutable catalog descriptor. A schema rename can change the qualified
/// name without rebuilding the descriptor cached by relation ID.
#[derive(Clone)]
pub struct Relation {
    descriptor: Arc<RelationDescriptor>,
    // Scan-local prefix of the descriptor's validated secondary indexes.
    readable_indexes: usize,
    virtuals: query::VirtualColumns,
    // None bypasses RLS. An empty policy list is default-deny.
    pub(crate) policies: Option<Arc<[RowPolicy]>>,
    pub(crate) triggers: Option<Arc<[TriggerDescriptor]>>,
    pub(crate) family: Option<Arc<[Relation]>>,
    pub(crate) mapping: Option<Arc<crate::partition::AttributeMap>>,
    pub(crate) ancestors: Option<Arc<[(Oid, crate::partition::PartitionMap)]>>,
    pub schema_name: Arc<str>,
}

pub enum PolicyCheck<'a> {
    Expression(query::Expr),
    Query(Box<query::Query<'a>>),
}

pub enum PolicyDecision<'a> {
    Allowed,
    Denied,
    Restricted(&'a str),
}

pub(crate) struct RowPolicy {
    pub check_query: Option<String>,
    pub name: String,
    pub permissive: bool,
    pub using: Option<row_store::RowExpression>,
    pub check: Option<row_store::RowExpression>,
}

pub struct RelationDescriptor {
    pub name: String,
    pub primary_name: Option<String>,
    primary_index_oid: Option<Oid>,
    oid: Oid,
    revision: NonZeroU64,
    prepared_revision: NonZeroU64,
    checks: Vec<Check>,
    defaults: Defaults,
    records: Vec<(usize, Vec<SqlType>)>,
    indexes: Vec<IndexDescriptor>,
    storage: Storage,
}

/// Decode only on descriptor fill. Most tables have no defaults, so
/// allocate slots only when the first expression is encountered.
#[derive(Default)]
pub(crate) struct Defaults {
    values: Vec<Option<Arc<query::Expr>>>,
    generated: Vec<(usize, row_store::RowExpression)>,
    generated_calls: Vec<Oid>,
    identities: Vec<(usize, bool, crate::SequenceCounter)>,
    bytes: usize,
}

impl Defaults {
    pub(crate) fn load(
        owner: Oid,
        schema: &catalog_types::native_table::VersionedColumns,
        reader: Reader<'_>,
    ) -> Result<(Self, query::VirtualColumns)> {
        Self::load_columns(owner, schema, reader, false)
    }

    pub(crate) fn load_columns(
        owner: Oid,
        schema: &catalog_types::native_table::VersionedColumns,
        reader: Reader<'_>,
        virtual_only: bool,
    ) -> Result<(Self, query::VirtualColumns)> {
        let mut result = Self::default();
        let live = schema.columns.iter().filter(|c| c.lifetime.contains(schema.generation));
        let mut ids = None;
        let mut virtuals = std::collections::BTreeMap::new();
        for (slot, column) in live.clone().enumerate() {
            if !virtual_only {
                if let Some(identity) = &column.definition.identity {
                    let sequence = reader.identity_sequence(identity)?;
                    result.bytes += sequence.heap_bytes();
                    result.identities.push((slot, identity.always, sequence));
                }
            }
            let storage = &column.definition.storage;
            if !virtual_only && !storage.has_current_default && !column.definition.generated
                && column.definition.identity.is_none()
            {
                if let Some(ty) = column.definition.sql_type.as_ref().filter(|ty| ty.is_domain()) {
                    let domain = reader.require::<crate::records::TypeDefinition>(ty.oid())?;
                    if let Some(node) = domain.typdefaultbin {
                        result.load_default(slot, node.as_bytes(), reader)?;
                    }
                }
            }
            if !storage.current_default_is_expression || (virtual_only && !storage.virtual_only) {
                continue;
            }
            if column.definition.generated {
                let expr = reader.resolver().generation_expression(owner, &storage.current_default)?;
                let expr = if storage.virtual_only {
                    result.bytes += storage.current_default.len() + size_of::<query::Expr>();
                    virtuals.insert(storage.id, expr);
                    if column.definition.nullable {
                        continue;
                    }
                    &virtuals[&storage.id]
                } else { &expr };
                let slots = ids.get_or_insert_with(|| live.clone().map(|c| c.definition.storage.id).collect::<Vec<_>>());
                let program = reader.compiler.ok_or(Error::UnsupportedConstraint)?(&crate::expression::specialize_tableoid(expr, owner), slots)?;
                result.bytes += program.heap_bytes();
                result.generated_calls.extend(expr.called_functions());
                result.generated.push((slot, program));
                continue;
            }
            result.load_default(slot, &storage.current_default, reader)?;
        }
        Ok((result, query::VirtualColumns::new(virtuals)))
    }

    fn load_default(&mut self, slot: usize, data: &[u8], reader: Reader<'_>) -> Result<()> {
        let expr = query::codec::decode_default(data, &reader.resolver())
            .map_err(|_| Error::InvalidCatalog)?;
        self.values.resize(slot + 1, None);
        self.values[slot] = Some(Arc::new(expr));
        self.bytes += data.len() + size_of::<query::Expr>() + 2 * size_of::<usize>();
        Ok(())
    }
}

enum Storage {
    Foreign(RowCodec),
    Leaf(LeafStorage),
    Partitioned {
        codec: RowCodec,
        routing: Option<Vec<crate::partition::Dispatch>>,
        leaves: Vec<Relation>,
    },
}

/// Planner-facing identity of a ready index. A clustered key shares the
/// base tablet and has no corresponding secondary write target.
#[derive(Clone, Copy)]
pub struct LogicalIndex<'a> {
    pub name: &'a [u8],
    pub oid: Oid,
    pub column: u64,
    pub tablet: TabletId,
    pub primary: bool,
    pub partial: bool,
    pub exclusion: bool,
    pub timing: crate::ConstraintTiming,
}

pub struct IndexDescriptor {
    pub expression_key: Option<(String, sql_types::Oid)>,
    pub primary: bool,
    pub exclusion_fields: Vec<String>,
    pub timing: crate::ConstraintTiming,
    pub exclusion: bool,
    pub partial: bool,
    pub oid: Oid,
    pub name: Vec<u8>,
    pub column: u64,
}

impl std::ops::Deref for Relation {
    type Target = RelationDescriptor;
    fn deref(&self) -> &Self::Target {
        &self.descriptor
    }
}

impl Reader<'_> {
    pub(crate) fn cached_relation(
        self,
        class: &Class,
        table: impl FnOnce() -> Result<Table>,
    ) -> Result<Relation> {
        let load = || table()?.descriptor(Some(self));
        match self.cache {
            Some(cache) => cache.load(
                self.snapshot,
                Class::DEF.tablet(self.db),
                &row_store::key(i64::from(class.oid)),
                load,
            ),
            None => load(),
        }
    }
}

impl Table {
    /// Physical operations may use a layout whose attributes are not yet
    /// published. Only SQL opens resolve stored expressions against pg_attribute.
    pub fn into_descriptor(self) -> Result<Relation> {
        self.descriptor(None)
    }

    pub(crate) fn descriptor(self, reader: Option<Reader<'_>>) -> Result<Relation> {
        let base = self.write_target();
        i64::try_from(self.revision.get())?;
        let (defaults, virtuals) = match reader.filter(|_| self.oid >= Oid(crate::FIRST)) {
            Some(reader) => Defaults::load(self.oid, &self.schema, reader)?,
            None => Default::default(),
        };
        let mut codec = RowCodec::new(self.schema)
            .map_err(|_| Error::InvalidCatalog)?;
        if self.oid < Oid(crate::FIRST) {
            codec.bind_catalog_acls();
        }
        if let Some(reader) = reader.filter(|_| self.oid >= Oid(crate::FIRST)) {
            let class = reader.require::<Class>(self.oid)?;
            if let Some(options) = class.reloptions {
                if let Some(target) = options.trim_matches(['{', '}']).split(',')
                    .find_map(|option| option.strip_prefix("toast_tuple_target="))
                {
                    codec.set_toast_target(target.parse().map_err(|_| Error::InvalidCatalog)?);
                }
            }
        }
        let mut checks = Vec::new();
        let mut records = Vec::new();
        if let Some(reader) = reader.filter(|_| self.oid >= Oid(crate::FIRST)) {
            let resolver = reader.resolver();
            checks = reader.domain_checks(&codec, |_| true)?;
            for (name, expr) in resolver.checks(self.oid)? {
                checks.push(Check::compile(
                    self.compiler.ok_or(Error::UnsupportedConstraint)?,
                    self.oid,
                    &codec,
                    &virtuals,
                    name,
                    &expr,
                )?);
            }
        }
        if !self.record_types.is_empty() {
            for (slot, column) in codec.columns().iter().enumerate() {
                let ty = column.column_type.sql_type.base_type();
                if let Some((_, fields)) = self.record_types.iter().find(|(oid, _)| *oid == ty.oid()) {
                    records.push((slot, fields.clone()));
                }
            }
        }
        codec.bind_record_columns(&records);
        let mut indexes = Vec::with_capacity(self.indexes.len());
        let mut targets = Vec::with_capacity(self.indexes.len());
        let compiler = crate::IndexCompiler::new(self.compiler, &codec, self.index_owner.as_deref(), &virtuals);
        // Keep the readable prefix in catalog order. Diagnostics also need
        // names and key columns for conflicts with the write-only suffix.
        let mut definitions = self.indexes;
        let valid = definitions.iter().filter(|i| i.readable()).count();
        if valid != definitions.len() {
            definitions.sort_by_key(|i| !i.readable());
        }
        for index in definitions {
            let (encoding, parts) = if let Some(encoding) = index.catalog_encoding {
                (encoding, Vec::new())
            } else if let Some(encoding) = index.access.projected_encoding() {
                (encoding, compiler.parts(&index.parts)?)
            } else if index.parts.is_empty() {
                codec.column_key(index.column).map_err(|_| Error::InvalidCatalog)?
            } else {
                (IndexEncoding::Tuple, compiler.parts(&index.parts)?)
            };
            let mut exclusion_fields = Vec::new();
            if matches!(index.access, crate::IndexAccess::GistExclusion(_)) {
                for part in &index.parts {
                    let label = match part {
                        crate::IndexPart::Column(id, _) => codec.columns().iter().find(|c| c.id == *id)
                            .map(|c| String::from_utf8_lossy(&c.name).into_owned()),
                        crate::IndexPart::Expression(expr, _) => expr.label.clone(),
                        _ => None,
                    };
                    exclusion_fields.push(label.ok_or(Error::UnsupportedConstraint)?);
                }
            }
            let expression_key = match (&index.parts[..], reader) {
                ([crate::IndexPart::Expression(expr, _)], Some(reader)) if index.unique && virtuals.is_empty() =>
                    expr.diagnostic_key(reader, self.oid),
                _ => None,
            };
            indexes.push(IndexDescriptor {
                expression_key,
                primary: index.primary,
                exclusion_fields,
                timing: index.timing,
                exclusion: index.exclusion,
                partial: index.predicate.is_some(),
                oid: index.oid,
                name: index.name,
                column: index.column,
            });
            let predicate = compiler.predicate(index.predicate.as_deref())?;
            targets.push(IndexTarget {
                predicate,
                parts,
                tablet: index.tablet,
                column: index.column,
                unique: index.unique && index.timing == crate::ConstraintTiming::Immediate,
                nulls_not_distinct: index.nulls_not_distinct,
                building: !index.valid,
                encoding,
            });
        }
        let write_only = targets.split_off(valid);
        Ok(Relation {
            readable_indexes: valid,
            virtuals,
            schema_name: "".into(),
            ancestors: Default::default(),
            triggers: None,
            policies: None,
            mapping: None,
            family: None,
            descriptor: Arc::new(RelationDescriptor {
                checks,
                defaults,
                records,
                oid: self.oid,
                revision: self.revision,
                prepared_revision: self.revision.get().checked_sub(self.index_revisions)
                    .and_then(NonZeroU64::new).ok_or(Error::InvalidCatalog)?,
                name: self.name,
                primary_name: self.primary_name,
                primary_index_oid: self.primary_index_oid,
                indexes,
                storage: Storage::Leaf(LeafStorage {
                    base,
                    codec,
                    indexes: targets,
                    write_only,
                }),
            }),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(i64)]
pub enum TriggerEvent {
    Insert = 4,
    Delete = 8,
    Update = 16,
    Truncate = 32,
}

pub struct TriggerDefinition<'a> {
    pub linked: Option<crate::TableName<'a>>,
    pub function: Oid,
    pub event: i64,
    pub arguments: &'a [&'a str],
    pub old_table: Option<&'a str>,
    pub new_table: Option<&'a str>,
    pub columns: &'a [&'a str],
    pub condition: Option<&'a query::Expr>,
    pub replace: bool,
    pub timing: Option<crate::ConstraintTiming>,
}

pub enum TriggerProgram {
    SuppressRedundantUpdates,
    Block(String),
}

#[derive(Clone, Copy)]
pub struct TriggerChange<'a> {
    pub name: Option<&'a str>,
    pub user_only: bool,
    pub mode: sql_types::postgres::TriggerMode,
    pub only: bool,
}

pub struct TriggerDescriptor {
    pub oid: Oid,
    pub definer: Option<Oid>,
    pub inherited: bool,
    pub mode: sql_types::postgres::TriggerMode,
    pub constraint: Oid,
    pub constraint_timing: crate::ConstraintTiming,
    pub name: String,
    pub condition: Option<std::sync::Arc<query::Expr>>,
    /// Storage IDs of UPDATE OF columns. Other events ignore this list.
    pub columns: Vec<u64>,
    pub(crate) kind: i64,
    pub function: Oid,
    pub program: TriggerProgram,
    pub old_table: Option<String>,
    pub new_table: Option<String>,
    pub arguments: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TriggerTiming {
    Before,
    After,
    InsteadOf,
}

impl TriggerDescriptor {
    /// PostgreSQL's pg_trigger.tgtype combines timing, level and all events.
    pub fn event_mask(&self) -> u8 { self.kind as u8 }

    pub fn timing(&self) -> TriggerTiming {
        if self.kind & 64 != 0 {
            TriggerTiming::InsteadOf
        } else if self.kind & 2 != 0 {
            TriggerTiming::Before
        } else {
            TriggerTiming::After
        }
    }

    pub fn row_level(&self) -> bool { self.kind & 1 != 0 }

    pub fn fires_on(&self, event: TriggerEvent) -> bool { self.kind & event as i64 != 0 }

    /// UPDATE OF depends on the SET list, even if the values do not change.
    pub fn matches_columns(&self, event: TriggerEvent, assigned: &[u64]) -> bool {
        event != TriggerEvent::Update || self.columns.is_empty()
            || self.columns.iter().any(|id| assigned.contains(id))
    }
}

impl Relation {
    pub fn existing_null(&self, slot: usize) -> Error {
        Error::ExistingNull {
            schema: self.schema_name.to_string(),
            table: self.name.clone(),
            column: String::from_utf8_lossy(&self.codec().columns()[slot].name).into_owned(),
        }
    }

    pub fn has_row_security(&self) -> bool { self.policies.is_some() }

    pub fn policy_allows(&self, row: &[values::ScalarValue], new: bool) -> error::Result<bool> {
        let decision = self.policy_decision(row, new, |_| Err(Error::UnsupportedConstraint.into()))?;
        Ok(matches!(decision, PolicyDecision::Allowed))
    }

    pub fn policy_decision(
        &self, row: &[values::ScalarValue], new: bool, evaluate: impl Fn(&str) -> error::Result<bool>,
    ) -> error::Result<PolicyDecision<'_>> {
        let Some(policies) = &self.policies else { return Ok(PolicyDecision::Allowed) };
        let accepts = |policy: &RowPolicy| -> error::Result<bool> {
            if new {
                if let Some(query) = &policy.check_query { return evaluate(query); }
            }
            let expression = if new { policy.check.as_ref().or(policy.using.as_ref()) } else { policy.using.as_ref() };
            let Some(expression) = expression else { return Ok(true) };
            Ok(expression.evaluate(row)? == values::ScalarValue::boolean(true))
        };
        // A restrictive policy never grants access on its own.
        let mut granted = false;
        for policy in policies.iter().filter(|p| p.permissive) {
            if accepts(policy)? { granted = true; break; }
        }
        if !granted { return Ok(PolicyDecision::Denied); }
        for policy in policies.iter().filter(|p| !p.permissive) {
            if !accepts(policy)? { return Ok(PolicyDecision::Restricted(&policy.name)); }
        }
        Ok(PolicyDecision::Allowed)
    }

    pub fn triggers(&self) -> &[TriggerDescriptor] {
        self.triggers.as_deref().unwrap_or_default()
    }

    pub fn row_triggers(&self, event: TriggerEvent) -> impl Iterator<Item = &TriggerDescriptor> {
        self.triggers().iter()
            .filter(move |t| t.row_level() && t.fires_on(event))
    }

    pub fn has_triggers(&self) -> bool {
        self.triggers.as_ref().is_some_and(|t| !t.is_empty())
    }

    pub fn statement_triggers(&self, event: TriggerEvent, before: bool) -> impl Iterator<Item = &TriggerDescriptor> {
        self.triggers().iter()
            .filter(move |t| !t.row_level() && (t.timing() == TriggerTiming::Before) == before && t.fires_on(event))
    }

    pub fn in_schema(mut self, schema: &str) -> Self {
        if self.schema_name.as_ref() != schema {
            self.schema_name = schema.into();
        }
        self
    }

    pub fn oid(&self) -> Oid {
        self.oid
    }
    pub fn version(&self) -> RelationVersion {
        RelationVersion {
            oid: self.oid,
            revision: self.revision,
        }
    }
    /// Compare only after rebinding under the statement locks. The actual
    /// writer and plan cache must still use the full relation version.
    pub fn prepared_write_version(&self) -> RelationVersion {
        RelationVersion { oid: self.oid, revision: self.prepared_revision }
    }

    /// Checks are bound to this revision's attribute identities. Adding,
    /// validating or dropping a constraint publishes a new revision.
    pub fn check_row(&self, row: &[values::ScalarValue], notice: &dyn Fn(String), calls: Option<&row_store::RowCall<'_>>) -> error::Result<()> {
        for check in &self.checks {
            if let Some(call) = calls {
                check.verify_with_calls(&self.name, row, Some(notice), call)?;
            } else {
                check.verify(&self.name, row, Some(notice))?;
            }
        }
        Ok(())
    }

    /// A clustered primary index has a catalog identity but shares the base tablet.
    pub fn primary_index_oid(&self) -> Option<Oid> {
        self.primary_index_oid
    }

    /// A direct key lookup reads the base tablet. Single-column bootstrap
    /// indexes on that tablet have no separate logical index descriptor.
    pub fn primary_probe_key(&self) -> Option<(&str, u64)> {
        let [slot] = self.codec().primary_slots() else { return None };
        let column = self.codec().columns().get(*slot)?;
        let name = self.primary_name.as_deref().or_else(|| {
            let definition = crate::TABLES.iter().find(|d| d.oid == self.oid)?;
            let index = definition.indexes.iter().find(|index| {
                index.primary && matches!(index.keys, [key] if column.name == key.as_bytes())
            })?;
            Some(index.name)
        })?;
        Some((name, column.id))
    }

    pub fn is_temporary(&self) -> bool {
        crate::temporary_schema(&self.schema_name)
    }

    pub fn record_fields(&self) -> &[(usize, Vec<SqlType>)] {
        &self.records
    }

    /// DDL constructs its storage descriptor before publishing pg_attrdef.
    /// Refresh only generated virtual attributes in the new command snapshot,
    /// leaving physical inputs and index programs untouched.
    pub(crate) fn resolve_virtuals(&mut self, reader: Reader<'_>) -> Result<Vec<(usize, row_store::RowExpression)>> {
        let class = reader.require::<Class>(self.oid())?;
        let schema = reader.column_schema(&class)?;
        let (values, virtuals) = Defaults::load_columns(self.oid(), &schema, reader, true)?;
        self.virtuals = virtuals;
        Ok(values.generated)
    }

    pub fn identity_sequence(&self, slot: usize) -> Option<(bool, &crate::SequenceCounter)> {
        self.defaults.identities.iter().find(|(index, ..)| *index == slot).map(|(_, always, seq)| (*always, seq))
    }

    pub fn virtual_columns(&self) -> &query::VirtualColumns {
        &self.virtuals
    }

    // Cache procedure identities with the descriptor, never a role's
    // permission to invoke them. ACL changes need no table revision.
    pub fn write_functions(&self) -> impl Iterator<Item = Oid> + '_ {
        self.defaults.generated_calls.iter()
            .chain(self.checks.iter().flat_map(|check| check.calls.iter())).copied()
    }

    pub fn generated_columns(&self) -> &[(usize, row_store::RowExpression)] {
        &self.defaults.generated
    }

    pub fn default_expression(&self, slot: usize) -> Option<Arc<query::Expr>> {
        self.defaults.values.get(slot)?.clone()
    }

    /// Physical key fields of a bootstrap index bound to this relation.
    pub fn catalog_index_keys(&self, oid: Oid) -> Option<&'static [&'static str]> {
        let definition = crate::TABLES.iter().find(|d| d.oid == self.version().oid)?;
        definition.indexes.iter().find(|index| index.oid == oid).map(|index| index.keys)
    }

    /// Match a leading sequence of physical slots to a bootstrap index.
    /// The descriptor exposes its first column only, so verify the entire
    /// requested prefix against the catalog definition.
    pub fn catalog_index(&self, encoding: IndexEncoding, slots: &[usize]) -> Option<Oid> {
        let definition = crate::TABLES.iter().find(|d| d.oid == self.version().oid)?;
        definition.indexes.iter().find_map(|index| {
            if slots.is_empty() || slots.len() > index.keys.len() || !slots.iter().zip(index.keys).all(|(&slot,name)|
                self.codec().columns().get(slot).is_some_and(|c| c.name == name.as_bytes()))
            {
                return None;
            }
            let target = self.index_target(index.oid).ok()?;
            (target.encoding == encoding).then_some(index.oid)
        })
    }

    /// Enumerate ready leaf indexes for SQL metadata, including a clustered
    /// primary key. The first key column follows declaration order.
    pub fn logical_indexes(&self) -> impl Iterator<Item = LogicalIndex<'_>> {
        self.leaf().ok().into_iter().flat_map(|leaf| {
            let primary = self.primary_index_oid.zip(self.primary_name.as_ref())
                .map(|(oid, name)| LogicalIndex {
                    name: name.as_bytes(),
                    oid,
                    column: leaf.codec.columns()[leaf.codec.primary_slot()].id,
                    tablet: leaf.base.tablet,
                    primary: true,
                    partial: false,
                    exclusion: false,
                    timing: crate::ConstraintTiming::Immediate,
                });
            let secondary = self.indexes().iter().zip(&leaf.indexes).map(|(index, target)| {
                LogicalIndex {
                    name: &index.name,
                    oid: index.oid,
                    column: index.column,
                    tablet: target.tablet,
                    primary: index.primary,
                    partial: index.partial,
                    exclusion: index.exclusion,
                    timing: index.timing,
                }
            });
            primary.into_iter().chain(secondary)
        })
    }

    /// The planner only sees validated indexes.
    pub fn indexes(&self) -> &[IndexDescriptor] {
        &self.indexes[..self.readable_indexes]
    }

    // A build can include its owner's earlier changes. Readers pinned
    // before publication need the old heap, even if the new index's build
    // marker predates their snapshot. REINDEX keeps the OID but swaps roots.
    pub(crate) fn restrict_scan_indexes(&mut self, view: Reader<'_>) -> Result<()> {
        if self.oid() < Oid(crate::FIRST) { return Ok(()); }
        for (slot, index) in self.indexes().iter().enumerate() {
            let target = &self.leaf()?.indexes[slot];
            if target.tablet == self.leaf()?.base.tablet { continue; }
            if !view.get::<crate::records::IndexEntry>(index.oid)?
                .is_some_and(|entry| entry.indrelid == self.oid() && entry.indisvalid != 0)
                || !view.get::<Class>(index.oid)?
                    .is_some_and(|class| view.db.tablet(class.relfilenode) == target.tablet)
            {
                // Keep descriptor slots aligned with storage. The write
                // targets and the shared catalog descriptor are untouched.
                self.readable_indexes = slot;
                break;
            }
        }
        Ok(())
    }
    pub(crate) fn parent(
        class: &crate::records::Class,
        codec: RowCodec,
        routing: Option<Vec<crate::partition::Dispatch>>,
        leaves: Vec<Self>,
        programs: (Defaults, query::VirtualColumns),
    ) -> Result<Self> {
        Self::logical(class, Storage::Partitioned { codec, routing, leaves }, programs)
    }

    /// Only DDL binds this layout. Opening a foreign scan requires a handler.
    pub(crate) fn foreign_definition(
        class: &crate::records::Class, schema: &catalog_types::native_table::VersionedColumns, namespace: &str,
    ) -> Result<Self> {
        let codec = RowCodec::new(schema.clone()).map_err(|_| Error::InvalidCatalog)?;
        Ok(Self::logical(class, Storage::Foreign(codec), Default::default())?.in_schema(namespace))
    }

    fn logical(
        class: &crate::records::Class,
        storage: Storage,
        (defaults, virtuals): (Defaults, query::VirtualColumns),
    ) -> Result<Self> {
        let revision = NonZeroU64::new(class._revision.try_into()?).ok_or(Error::InvalidCatalog)?;
        Ok(Self {
            readable_indexes: 0,
            virtuals,
            schema_name: "".into(),
            ancestors: Default::default(),
            triggers: None,
            policies: None,
            mapping: None,
            family: None,
            descriptor: Arc::new(RelationDescriptor {
                name: class.relname.clone(),
                checks: Vec::new(),
                defaults,
                records: Vec::new(),
                oid: class.oid,
                primary_name: None,
                primary_index_oid: None,
                indexes: Vec::new(),
                revision,
                prepared_revision: revision,
                storage,
            }),
        })
    }

    pub fn is_partitioned(&self) -> bool {
        matches!(self.storage, Storage::Partitioned { .. })
    }

    pub fn leaf(&self) -> Result<&LeafStorage> {
        match &self.storage {
            Storage::Leaf(leaf) => Ok(leaf),
            Storage::Foreign(_) | Storage::Partitioned { .. } => Err(Error::WrongObjectType),
        }
    }
    pub fn codec(&self) -> &RowCodec {
        match &self.storage {
            Storage::Leaf(leaf) => &leaf.codec,
            Storage::Foreign(codec) | Storage::Partitioned { codec, .. } => codec,
        }
    }
    /// A parent can expose a locator only if every concrete member supplies it.
    /// The identifier must be paired with tableoid when scanning a family.
    pub fn has_rowid(&self) -> bool {
        let leaves = self.leaves();
        !leaves.is_empty() && leaves.iter().all(|leaf| {
            leaf.oid() >= Oid(crate::FIRST)
                && leaf.codec().columns().first().is_some_and(|c| {
                    c.id == crate::ROWID_COLUMN && c.visibility == catalog_types::ColumnVisibility::Hidden
                })
        })
    }

    pub fn has_descendants(&self) -> bool {
        self.family.is_some()
    }

    pub fn leaves(&self) -> &[Self] {
        if let Some(family) = &self.family {
            return family;
        }
        match &self.storage {
            Storage::Foreign(_) => &[],
            Storage::Leaf(_) => std::slice::from_ref(self),
            Storage::Partitioned { leaves, .. } => leaves,
        }
    }
    pub fn route(&self, row: &[values::ScalarValue]) -> error::Result<&Self> {
        self.find_leaf(row, false)
    }

    /// Find the leaf that holds an existing row. Unlike route, this needs no
    /// right on the functions of the partition key.
    pub fn locate(&self, row: &[values::ScalarValue]) -> error::Result<&Self> {
        self.find_leaf(row, true)
    }

    fn find_leaf(&self, row: &[values::ScalarValue], stored: bool) -> error::Result<&Self> {
        for (child, map) in self.ancestors.as_deref().unwrap_or_default() {
            if map.find_child(row, stored)? != *child {
                return Err(Error::PartitionViolation.into());
            }
        }
        match &self.storage {
            Storage::Leaf(_) => Ok(self),
            Storage::Foreign(_) | Storage::Partitioned { routing: None, .. } => Err(Error::WrongObjectType.into()),
            Storage::Partitioned { routing: Some(routing), leaves, .. } =>
                crate::partition::Dispatch::route(routing, leaves, row, stored),
        }
    }

    pub fn index_target(&self, id: Oid) -> Result<&IndexTarget> {
        let slot = self
            .indexes
            .iter()
            .position(|i| i.oid == id)
            .ok_or(Error::InvalidCatalog)?;
        let leaf = self.leaf()?;
        Ok(if slot < leaf.indexes.len() {
            &leaf.indexes[slot]
        } else {
            &leaf.write_only[slot - leaf.indexes.len()]
        })
    }

    /// Resolve the physical conflict while the target relation still
    /// describes the attempted write (including an unpublished rewrite).
    pub fn unique_key(&self, tablet: TabletId) -> Option<(String, Option<Vec<usize>>)> {
        if tablet == self.leaf().ok()?.base.tablet {
            return Some((self.primary_name.clone()?, Some(self.codec().primary_slots().to_vec())));
        }
        let index = self.index_for_tablet(tablet)?;
        let slots = match self.index_target(index.oid) {
            Ok(target) if !target.parts.is_empty() => target.parts.iter().take_while(|part| !matches!(part, row_store::KeyPart::Included(_))).map(|part| match part {
                row_store::KeyPart::Column(i, _) | row_store::KeyPart::RecordImage(i, _) => Some(*i),
                row_store::KeyPart::Record(..) | row_store::KeyPart::Expression(..) | row_store::KeyPart::Included(_) => None,
            }).collect(),
            _ => self.codec().columns().iter().position(|col| col.id == index.column).map(|i| vec![i]),
        };
        Some((String::from_utf8_lossy(&index.name).into_owned(), slots))
    }

    /// A single-column primary key lookup on a relation with one physical target.
    pub fn primary_probe(&self, column: u64) -> Option<(&[u8], row_store::UniqueProbe)> {
        if self.has_descendants() || self.is_partitioned() { return None; }
        if let Some(name) = &self.primary_name {
            if !self.codec().compact_primary() { return None; }
            return Some((name.as_bytes(), self.leaf().ok()?.unique_probe(None, &[column]).ok()?));
        }
        let index = self.indexes().iter().find(|i| i.primary)?;
        let target = self.index_target(index.oid).ok()?;
        if !target.unique { return None; }
        let probe = self.leaf().ok()?.unique_probe(Some(target), &[column]).ok()?;
        Some((&index.name, probe))
    }

    /// A non-null equality on this column identifies at most one row immediately.
    /// A partial or deferred index cannot provide this guarantee.
    pub fn immediate_unique_probe(&self, id: u64) -> Option<(&[u8], row_store::UniqueProbe)> {
        let leaf = self.leaf().ok()?;
        if let Some(name) = &self.primary_name {
            if let Ok(probe) = leaf.unique_probe(None, &[id]) {
                return Some((name.as_bytes(), probe));
            }
        }
        self.indexes().iter().find_map(|index| {
            if index.exclusion || index.partial || index.timing != crate::ConstraintTiming::Immediate {
                return None;
            }
            let target = self.index_target(index.oid).ok().filter(|target| target.unique)?;
            let probe = leaf.unique_probe(Some(target), &[id]).ok()?;
            Some((index.name.as_slice(), probe))
        })
    }

    pub fn deferred_index(&self, tablet: TabletId) -> bool {
        self.index_for_tablet(tablet).is_some_and(|index| index.timing != crate::ConstraintTiming::Immediate)
    }

    pub fn index_for_tablet(&self, tablet: TabletId) -> Option<&IndexDescriptor> {
        let leaf = self.leaf().ok()?;
        let slot = leaf.indexes.iter().chain(&leaf.write_only).position(|i| i.tablet == tablet)?;
        self.indexes.get(slot)
    }

    pub fn metadata(&self) -> catalog_types::Table {
        binding_metadata(&self.schema_name, self.version(), self.codec())
    }

    /// A program or default depends on the rights of a function's owner.
    /// GRANT, role membership and ownership change them without a new
    /// revision of this table, so compile them again for each snapshot.
    pub(crate) fn privileged(&self) -> bool {
        self.defaults.generated.iter().any(|(_, program)| program.privileged())
            || self.defaults.values.iter().flatten().any(|expr| expr.owner_rights() != query::OwnerRights::Unneeded)
            || self.checks.iter().any(Check::privileged)
            || self.leaf().is_ok_and(|leaf| leaf.indexes.iter().chain(&leaf.write_only).any(|index| {
                index.predicate.as_ref().is_some_and(row_store::RowExpression::privileged)
                    || index.parts.iter().any(|part| match part {
                        row_store::KeyPart::Expression(program, _) | row_store::KeyPart::Record(program, ..) => program.privileged(),
                        _ => false,
                    })
            }))
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        const ARC: usize = 2 * size_of::<usize>();
        ARC + size_of::<RelationDescriptor>()
            + ARC
            + self.schema_name.len()
            + self.name.capacity()
            + self.primary_name.as_ref().map_or(0, String::capacity)
            + self.indexes.capacity() * size_of::<IndexDescriptor>()
            + self
                .indexes
                .iter()
                .map(|i| i.name.capacity())
                .sum::<usize>()
            + self.leaf().map_or(0, |l| l.indexes.capacity() + l.write_only.capacity()) * size_of::<IndexTarget>()
            + self.defaults.values.capacity() * size_of::<Option<Arc<query::Expr>>>()
            + self.defaults.identities.capacity() * size_of::<(usize, bool, crate::SequenceCounter)>()
            + self.defaults.generated.capacity() * size_of::<(usize, row_store::RowExpression)>()
            + self.defaults.generated_calls.capacity() * size_of::<Oid>()
            + self.defaults.bytes
            + self.checks.capacity() * size_of::<Check>()
            + self.checks.iter().map(Check::heap_bytes).sum::<usize>()
            + self.records.capacity() * size_of::<(usize, Vec<SqlType>)>()
            + self
                .records
                .iter()
                .map(|(_, fields)| fields.capacity() * size_of::<SqlType>())
                .sum::<usize>()
            + self.leaf().map_or(0, |l| {
                l.indexes.iter().chain(&l.write_only)
                    .map(IndexTarget::expression_bytes)
                    .sum::<usize>()
            })
            + self.codec().heap_bytes()
    }
}

pub(crate) fn binding_metadata(namespace: &str, version: RelationVersion, codec: &RowCodec) -> catalog_types::Table {
    catalog_types::Table {
        schema: namespace.as_bytes().to_vec(),
        id: version.oid,
        version: version.revision,
        columns: codec.columns().iter()
            .filter(|c| c.visibility != catalog_types::ColumnVisibility::Hidden)
            .cloned().collect(),
    }
}
