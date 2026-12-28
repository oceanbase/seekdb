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

//! Generate metadata from the same catalog snapshot used for binding.
use super::*;
use values::ScalarValue;

mod column_usage;
mod domains;
mod routines;

fn text(input: impl AsRef<[u8]>) -> ScalarValue {
    ScalarValue::binary(input.as_ref().into())
}

impl Resolver<'_, '_> {
    pub fn relation_is_updatable(self, oid: Oid, triggers: bool) -> Result<i32> {
        let Some(class) = self.reader.get::<Class>(oid)? else { return Ok(0) };
        let mut writes = crate::view::WriteCapabilities::new(triggers);
        Ok(writes.get(self.reader, &class)?.events.mask())
    }

    pub fn column_is_updatable(self, oid: Oid, number: i16, triggers: bool) -> Result<bool> {
        if number <= 0 {
            return Ok(false);
        }
        let Some(class) = self.reader.get::<Class>(oid)? else { return Ok(false) };
        let mut writes = crate::view::WriteCapabilities::new(triggers);
        Ok(writes.get(self.reader, &class)?.column(number as u64).updatable())
    }

    pub fn object_acl(self, class: Oid, id: Oid, sub: i32) -> Result<Option<String>> {
        let read = self.reader;
        Ok(match class {
            c if c == Class::DEF.oid && sub != 0 => {
                let Ok(number) = i16::try_from(sub) else { return Ok(None) };
                let key = Attribute::key_for(id, number);
                read.get::<Attribute>(key)?.and_then(|a| a.attacl)
            }
            c if c == Class::DEF.oid => read.get::<Class>(id)?.and_then(|r| r.relacl),
            c if c == Language::DEF.oid => read.get::<Language>(id)?.and_then(|r| r.lanacl),
            c if c == LargeObject::DEF.oid => read.get::<LargeObjectMetadata>(id)?.and_then(|r| r.lomacl),
            c if c == Proc::DEF.oid => read.get::<Proc>(id)?.and_then(|r| r.proacl),
            c if c == TypeDefinition::DEF.oid => read.get::<TypeDefinition>(id)?.and_then(|r| r.typacl),
            c if c == Database::DEF.oid => read.get::<Database>(id)?.and_then(|r| r.datacl),
            c if c == Namespace::DEF.oid => read.get::<Namespace>(id)?.and_then(|r| r.nspacl),
            _ => None,
        })
    }

    /// A constraint error can expose a whole key only when every part
    /// of the key is readable, including at deferred validation time.
    pub fn can_read_columns(self, oid: Oid, columns: &[u64]) -> Result<bool> {
        use sql_types::postgres::acl::Privileges;
        let class = self.reader.require::<Class>(oid)?;
        let access = self.reader.column_access(&class, self.current_role()?, Privileges::default(), true)?;
        Ok(access.is_none_or(|a| columns.iter().all(|&id| a.allows(id, Privileges::SELECT))))
    }

    pub fn has_column_privilege(
        self, oid: Oid, column: Option<crate::AttributeColumn<'_>>, role: Oid,
        modes: sql_types::postgres::acl::Privileges, options: sql_types::postgres::acl::Privileges,
    ) -> Result<Option<bool>> {
        let Some(class) = self.reader.get::<Class>(oid)? else { return Ok(None) };
        let role = if self.reader.get::<Role>(role)?.is_some() { role } else { Oid::INVALID };
        self.reader.has_column_grant(&class, column, role, modes, options)
    }

    pub fn has_object_privilege(
        self, oid: Oid, role: Oid, modes: sql_types::postgres::acl::Privileges,
        options: sql_types::postgres::acl::Privileges, kind: AclKind,
    ) -> Result<Option<bool>> {
        if kind == AclKind::Function {
            return self.reader.get::<Proc>(oid)?
                .map(|row| self.reader.has_acl(&row, role, modes, options)).transpose();
        }
        if kind == AclKind::Type {
            let Some(mut row) = self.reader.get::<TypeDefinition>(oid)? else { return Ok(None) };
            // An array of multiranges goes through both ownership links.
            if row.typelem != Oid::INVALID && row.typcategory == "A" {
                row = self.reader.require::<TypeDefinition>(row.typelem)?;
            }
            if row.typtype == "m" {
                let owner = self.multirange_owner(row.oid)?.ok_or(Error::InvalidCatalog)?;
                row = self.reader.require::<TypeDefinition>(owner)?;
            }
            return self.reader.has_acl(&row, role, modes, options).map(Some);
        }
        if kind == AclKind::Language {
            return self.reader.get::<Language>(oid)?
                .map(|row| self.reader.has_acl(&row, role, modes, options)).transpose();
        }
        if kind == AclKind::LargeObject {
            return self.reader.get::<LargeObjectMetadata>(oid)?
                .map(|row| self.reader.has_acl(&row, role, modes, options)).transpose();
        }
        if kind == AclKind::Database {
            return self.reader.get::<Database>(oid)?
                .map(|row| self.reader.has_acl(&row, role, modes, options)).transpose();
        }
        if kind == AclKind::Schema {
            return self.reader.get::<Namespace>(oid)?
                .map(|row| self.reader.has_acl(&row, role, modes, options)).transpose();
        }
        let Some(class) = self.reader.get::<Class>(oid)? else { return Ok(None) };
        if kind == AclKind::Sequence && class.relkind != "S" {
            return Err(Error::NotSequence(class.relname));
        }
        let role = if role != Oid::INVALID && self.reader.get::<Role>(role)?.is_none() {
            Oid::INVALID
        } else {
            role
        };
        let granted = !self.reader.relation_rights(&class, role)?.intersection(modes).is_empty()
            || (!options.is_empty() && !self.reader.relation_options(&class, role)?.intersection(options).is_empty());
        Ok(Some(granted))
    }

    pub fn sequence_parameters(self, oid: Oid, role: Oid) -> Result<Vec<ScalarValue>> {
        let class = self.reader.get::<Class>(oid)?.ok_or(Error::TableNotFound)?;
        if class.relkind != "S" {
            return Err(Error::NotSequence(class.relname));
        }
        self.reader.check_sequence(&class, role, crate::SequenceAccess::Parameters)?;
        let s = self.reader.require::<Sequence>(oid)?;
        Ok([s.seqstart, s.seqmin, s.seqmax, s.seqincrement, s.seqcycle, s.seqcache, i64::from(s.seqtypid)]
            .into_iter().map(ScalarValue::bigint).collect())
    }

    pub fn sequence_row(
        self, oid: Oid, role: Oid, tx: &dyn catalog_storage::SequenceRead,
    ) -> Result<Vec<ScalarValue>> {
        let class = self.reader.get::<Class>(oid)?.ok_or(Error::TableNotFound)?;
        if class.relkind != "S" {
            return Err(Error::NotSequence(class.relname));
        }
        self.reader.check_sequence(&class, role, crate::SequenceAccess::Select)?;
        let p = self.sequence_position(&class, tx)?.ok_or(Error::InvalidCatalog)?;
        Ok(vec![ScalarValue::bigint(p.value), ScalarValue::bigint(p.log_cnt.into()), ScalarValue::bigint(p.called.into())])
    }

    pub(crate) fn sequence_data(
        self, oid: Oid, role: Oid, tx: &dyn catalog_storage::Edit,
    ) -> Result<Vec<ScalarValue>> {
        use sql_types::postgres::acl::Privileges;
        let hidden = || vec![ScalarValue::NULL; 3];
        let Some(class) = self.reader.get::<Class>(oid)? else {
            return Ok(hidden());
        };
        if class.relkind != "S"
            || !self.path.can_access(&self.reader.require::<Namespace>(class.relnamespace)?.nspname)
            || !self.reader.relation_rights(&class, role)?.contains(Privileges::SELECT)
        {
            return Ok(hidden());
        }
        let p = self.sequence_position(&class, tx)?.ok_or(Error::InvalidCatalog)?;
        Ok(vec![
            ScalarValue::bigint(p.value),
            ScalarValue::bigint(p.called.into()),
            ScalarValue::bigint(sql_types::postgres::Lsn(p.page_lsn).packed()),
        ])
    }

    pub fn sequence_last_value(
        self, oid: Oid, role: Oid, tx: &dyn catalog_storage::Edit,
    ) -> Result<Option<i64>> {
        let class = self.reader.get::<Class>(oid)?.ok_or(Error::TableNotFound)?;
        if class.relkind != "S" {
            return Err(Error::NotSequence(class.relname));
        }
        let ns = self.reader.require::<Namespace>(class.relnamespace)?;
        if !self.path.can_access(&ns.nspname) {
            return Ok(None);
        }
        self.visible_sequence_value(&class, self.reader.relation_rights(&class, role)?, tx)
    }

    fn visible_sequence_value(
        self, class: &Class, rights: sql_types::postgres::acl::Privileges, tx: &dyn catalog_storage::SequenceRead,
    ) -> Result<Option<i64>> {
        use sql_types::postgres::acl::Privileges;
        if rights.intersection(Privileges::SELECT.union(Privileges::USAGE)).is_empty() {
            return Ok(None);
        }
        let position = self.sequence_position(class, tx)?;
        Ok(position.filter(|p| p.called).map(|p| p.value))
    }

    fn sequence_position(
        self, class: &Class, tx: &dyn catalog_storage::SequenceRead,
    ) -> Result<Option<catalog_storage::SequencePosition>> {
        let key = class.sequence_key(self.reader.db)?;
        Ok(tx.sequence_position(key)?)
    }

    /// information_schema exposes one row per SQL-standard trigger event.
    /// A SELECT grant alone is insufficient. Only the table owner and
    /// roles with its privileges may inspect the WHEN predicate.
    fn trigger_rows(
        self, class: &Class, role: Oid, database: &ScalarValue, schema: &ScalarValue,
        rows: &mut Vec<Vec<ScalarValue>>,
    ) -> Result<()> {
        use sql_types::postgres::acl::Privileges;
        let owner = self.has_role_id(role, class.relowner, "USAGE")?;
        if !owner {
            let columns = Privileges::INSERT.union(Privileges::UPDATE).union(Privileges::REFERENCES);
            let table = columns.union(Privileges::DELETE).union(Privileges::TRUNCATE).union(Privileges::TRIGGER);
            if self.reader.relation_rights(class, role)?.intersection(table).is_empty()
                && self.reader.has_column_grant(class, None, role, columns, Privileges::default())? != Some(true)
            {
                return Ok(());
            }
        }
        let mut triggers = self.reader.children::<Trigger>(Oid(2701), class.oid)?;
        triggers.sort_unstable_by(|a, b| a.tgname.cmp(&b.tgname));
        let mut ranks = std::collections::BTreeMap::<_, i64>::new();
        for t in triggers {
            if t.tgisinternal != 0 || t.tgtype & (4 | 8 | 16) == 0 { continue; }
            let condition = if owner {
                self.trigger_condition_sql(&t, false)?.map_or(ScalarValue::NULL, text)
            } else { ScalarValue::NULL };
            let action = text(self.trigger_action(&t)?);
            let orientation = t.orientation_label();
            let timing = t.timing_label();
            for (bit, event) in [(4, "INSERT"), (8, "DELETE"), (16, "UPDATE")] {
                if t.tgtype & bit == 0 { continue; }
                let rank = ranks.entry((bit, orientation, timing)).or_default();
                *rank += 1;
                rows.push(vec![
                    database.clone(), schema.clone(), text(&t.tgname), text(event),
                    database.clone(), schema.clone(), text(&class.relname), ScalarValue::bigint(*rank),
                    condition.clone(), action.clone(), text(orientation), text(timing),
                    t.tgoldtable.as_ref().map_or(ScalarValue::NULL, text),
                    t.tgnewtable.as_ref().map_or(ScalarValue::NULL, text),
                    ScalarValue::NULL, ScalarValue::NULL, ScalarValue::NULL,
                ]);
            }
        }
        Ok(())
    }

    fn lock_rows(self) -> Result<Vec<Vec<ScalarValue>>> {
        use catalog_storage::ObjectLockMode::*;
        let mut rows = Vec::new();
        let snapshot = self.reader.snapshot.lock_activity()?;
        let wait_start = |since: Option<std::time::SystemTime>| {
            since.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .and_then(|d| i64::try_from(d.as_micros()).ok())
                .and_then(sql_types::postgres::timestamp::from_unix)
                .map(ScalarValue::bigint)
                .unwrap_or(ScalarValue::NULL)
        };
        if !snapshot.advisory.is_empty() {
            let owners: std::collections::BTreeMap<_, _> =
                snapshot.owners.iter().map(|owner| (owner.client_id, owner.id)).collect();
            for lock in snapshot.advisory {
                let pid = lock.client_id;
                // A session-level lock can outlive the active transaction.
                let id = owners.get(&pid).copied().unwrap_or(0);
                rows.push(vec![
                    text("advisory"), ScalarValue::bigint(lock.database.into()),
                    ScalarValue::NULL, ScalarValue::NULL, ScalarValue::NULL, ScalarValue::NULL, ScalarValue::NULL,
                    ScalarValue::bigint(lock.class_id.into()), ScalarValue::bigint(lock.object_id.into()),
                    ScalarValue::bigint(lock.sub_id.into()), text(format!("{pid}/{id}")),
                    ScalarValue::bigint(i64::from(pid as i32)),
                    text(if lock.shared { "ShareLock" } else { "ExclusiveLock" }),
                    ScalarValue::bigint(lock.waiting_since.is_none().into()), ScalarValue::bigint(0),
                    wait_start(lock.waiting_since),
                ]);
            }
        }
        for catalog_storage::LockOwner { id, client_id: pid, waiting_for } in snapshot.owners {
            // SeekDB reserves a full transaction ID when it registers a
            // transaction. PG's xid is the low 32 bits of that identifier.
            let virtual_id = text(format!("{pid}/{}", id));
            // The waiting backend requests ShareLock on the writer's XID.
            // Its virtualtransaction still identifies the waiting transaction.
            if let Some((holder, since)) = waiting_for {
                rows.push(vec![
                    text("transactionid"), ScalarValue::NULL, ScalarValue::NULL, ScalarValue::NULL,
                    ScalarValue::NULL, ScalarValue::NULL, ScalarValue::bigint(i64::from(holder as u32)),
                    ScalarValue::NULL, ScalarValue::NULL, ScalarValue::NULL, virtual_id.clone(),
                    ScalarValue::bigint(i64::from(pid as i32)), text("ShareLock"),
                    ScalarValue::bigint(0), ScalarValue::bigint(0), wait_start(Some(since)),
                ]);
            }
            for (kind, vxid, xid, fast) in [
                ("virtualxid", virtual_id.clone(), ScalarValue::NULL, 1),
                ("transactionid", ScalarValue::NULL, ScalarValue::bigint(i64::from(id as u32)), 0),
            ] {
                rows.push(vec![
                    text(kind), ScalarValue::NULL, ScalarValue::NULL, ScalarValue::NULL, ScalarValue::NULL, vxid, xid, ScalarValue::NULL, ScalarValue::NULL, ScalarValue::NULL,
                    virtual_id.clone(), ScalarValue::bigint(i64::from(pid as i32)), text("ExclusiveLock"),
                    ScalarValue::bigint(1), ScalarValue::bigint(fast), ScalarValue::NULL,
                ]);
            }
        }
        for lock in snapshot.objects {
            let (database, relation) = DatabaseId::decode_relation_lock(lock.relation);
            let mode = match lock.mode {
                AccessShare => "AccessShareLock",
                RowShare => "RowShareLock",
                RowExclusive => "RowExclusiveLock",
                ShareUpdateExclusive => "ShareUpdateExclusiveLock",
                Share => "ShareLock",
                ShareRowExclusive => "ShareRowExclusiveLock",
                Exclusive => "ExclusiveLock",
                AccessExclusive => "AccessExclusiveLock",
            };
            let start = wait_start(lock.waiting_since);
            rows.push(vec![
                text("relation"), ScalarValue::bigint(database.0.into()), ScalarValue::bigint(relation.into()),
                ScalarValue::NULL, ScalarValue::NULL, ScalarValue::NULL, ScalarValue::NULL, ScalarValue::NULL, ScalarValue::NULL, ScalarValue::NULL,
                text(format!("{}/{}", lock.client_id, lock.id)),
                ScalarValue::bigint(i64::from(lock.client_id as i32)), text(mode),
                ScalarValue::bigint(lock.waiting_since.is_none().into()), ScalarValue::bigint(lock.fast_path.into()), start,
            ]);
        }
        Ok(rows)
    }

    pub fn metadata(self, view: SystemView, role: Oid, tx: &dyn catalog_storage::SequenceRead) -> Result<Vec<Vec<ScalarValue>>> {
        use SystemView::*;
        let reader = self.reader;
        let mut rows = Vec::new();
        if view == SecurityLabels {
            // No security label providers are installed.
            return Ok(rows);
        }
        if view == AvailableExtensions {
            for module in crate::NATIVE_EXTENSIONS {
                let installed = reader.lookup::<Extension>(Oid(3081), module.name.as_bytes())?;
                rows.push(vec![
                    text(module.name), text(module.version),
                    installed.map_or(ScalarValue::NULL, |row| text(row.extversion)),
                    text(module.description),
                ]);
            }
            return Ok(rows);
        }
        if view == Locks {
            return self.lock_rows();
        }
        if view == Stats {
            use sql_types::postgres::acl::Privileges;
            for stats in reader.all::<Statistic>()? {
                let class = reader.require::<Class>(stats.starelid)?;
                let attr = reader.require::<Attribute>(stats._key)?;
                if attr.attisdropped != 0 || self.has_column_privilege(class.oid,
                    Some(crate::AttributeColumn::Number(attr.attnum as i16)), role,
                    Privileges::SELECT, Default::default())? != Some(true) {
                    continue;
                }
                if class.relrowsecurity != 0 && !reader.superuser(role)?
                    && (class.relforcerowsecurity != 0 || !reader.role_privilege(role, class.relowner, "USAGE")?) {
                    continue;
                }
                let namespace = reader.require::<Namespace>(class.relnamespace)?;
                // pg_stats exposes anyarray. Its actual element type is the
                // analyzed attribute type for both MCVs and histogram bounds.
                let array = |raw: String| match attr.atttypid.array_type() {
                    Some(oid) => ScalarValue::polymorphic_array(raw.into_bytes().into(), oid),
                    None => text(raw),
                };
                let (common, frequencies, histogram) = match stats.stakind1 {
                    1 => (stats.stavalues1, stats.stanumbers1, stats.stavalues2),
                    2 => (None, None, stats.stavalues1),
                    _ => (None, None, None),
                };
                rows.push(vec![
                    text(namespace.nspname), text(class.relname), text(attr.attname),
                    ScalarValue::boolean(stats.stainherit != 0), ScalarValue::float(stats.stanullfrac.value()),
                    ScalarValue::bigint(stats.stawidth), ScalarValue::float(stats.stadistinct.value()),
                    common.map_or(ScalarValue::NULL, array), frequencies.map_or(ScalarValue::NULL, text),
                    histogram.map_or(ScalarValue::NULL, array), ScalarValue::NULL, ScalarValue::NULL,
                    ScalarValue::NULL, ScalarValue::NULL,
                ]);
            }
            return Ok(rows);
        }
        if view == UserMappings {
            for mapping in reader.all::<UserMapping>()? {
                let server = reader.require::<ForeignServer>(mapping.umserver)?;
                let user = if mapping.umuser == Oid::INVALID {
                    "public".to_owned()
                } else {
                    self.user_name(mapping.umuser)?
                };
                rows.push(vec![
                    ScalarValue::bigint(mapping.oid.into()), ScalarValue::bigint(server.oid.into()), text(server.srvname),
                    ScalarValue::bigint(mapping.umuser.into()), text(user), ScalarValue::NULL,
                ]);
            }
            return Ok(rows);
        }
        if view == Roles {
            for r in reader.all::<Role>()? {
                rows.push(vec![
                    text(r.rolname),
                    ScalarValue::bigint(r.rolsuper),
                    ScalarValue::bigint(r.rolinherit),
                    ScalarValue::bigint(r.rolcreaterole),
                    ScalarValue::bigint(r.rolcreatedb),
                    ScalarValue::bigint(r.rolcanlogin),
                    ScalarValue::bigint(r.rolreplication),
                    ScalarValue::bigint(r.rolconnlimit),
                    text("********".to_owned()),
                    r.rolvaliduntil.map_or(ScalarValue::NULL, ScalarValue::bigint),
                    ScalarValue::bigint(r.rolbypassrls),
                    ScalarValue::bigint(r.oid.into()),
                ]);
            }
            return Ok(rows);
        }
        if view == InfoEnabledRoles {
            for r in reader.all::<Role>()? {
                if reader.role_privilege(role, r.oid, "USAGE")? {
                    rows.push(vec![text(r.rolname)]);
                }
            }
            return Ok(rows);
        }
        let current = reader.require::<Database>(Oid(reader.db.0))?;
        if view == InfoApplicableRoles {
            let mut edges = std::collections::BTreeSet::from([(current.datdba, Role::DATABASE_OWNER, false)]);
            for grant in reader.all::<Membership>()? {
                edges.insert((grant.member, grant.roleid, grant.admin_option != 0));
            }
            for (member, parent, admin) in edges {
                if reader.role_privilege(role, member, "USAGE")? {
                    rows.push(vec![text(self.user_name(member)?), text(self.user_name(parent)?),
                        text(if admin { "YES" } else { "NO" })]);
                }
            }
            return Ok(rows);
        }
        let database = text(current.datname);
        if matches!(
            view,
            InfoRoutines
                | InfoParameters
                | InfoRoutineRoutineUsage
                | InfoRoutineColumnUsage
                | InfoRoutineSequenceUsage
                | InfoRoutineTableUsage
        ) {
            return self.routine_metadata(view, role, database);
        }
        if view == InfoColumnUdtUsage {
            return self.column_udt_usage(role, database);
        }
        if matches!(view, InfoDomains | InfoDomainConstraints | InfoCheckConstraints | InfoColumnDomainUsage) {
            return self.domain_metadata(view, role, database);
        }
        let schemas = reader.all::<Namespace>()?;
        if view == InfoSchemata {
            for schema in schemas {
                rows.push(vec![
                    database.clone(),
                    text(schema.nspname),
                    text(self.user_name(schema.nspowner)?),
                ]);
            }
            return Ok(rows);
        }
        let mut writes = crate::view::WriteCapabilities::default();
        let yes_no = |yes| text(if yes { "YES" } else { "NO" });
        for c in reader.all::<Class>()? {
            let kind = c.relkind.as_str();
            let schema = schemas
                .iter()
                .find(|n| n.oid == c.relnamespace)
                .ok_or(Error::InvalidCatalog)?;
            let ns = text(&schema.nspname);
            let name = text(&c.relname);
            match (view, kind) {
                (Sequences | InfoSequences, "S") => {
                    let owner = self.user_name(c.relowner)?;
                    let rights = reader.relation_rights(&c, role)?;
                    let seq = reader.require::<Sequence>(c.oid)?;
                    let int = ScalarValue::bigint;
                    if view == InfoSequences {
                        let visible = !rights.is_empty() || role == c.relowner
                            || self.has_role(&self.user_name(role)?, &owner, "USAGE")?;
                        if !visible || reader.outgoing(ObjectAddress::relation(c.oid))?.iter().any(|d| d.deptype == "i") {
                            continue;
                        }
                        let ty = Oid::as_builtin(seq.seqtypid).ok_or(Error::InvalidCatalog)?;
                        rows.push(vec![
                            database.clone(), ns, name, text(ty.display_name()), int(i64::from(ty.len_bytes()) * 8),
                            int(2), int(0), text(seq.seqstart.to_string()), text(seq.seqmin.to_string()),
                            text(seq.seqmax.to_string()), text(seq.seqincrement.to_string()),
                            text(if seq.seqcycle != 0 { "YES" } else { "NO" }),
                        ]);
                    } else {
                        let last = self.visible_sequence_value(&c, rights, tx)?;
                        rows.push(vec![
                            ns, name, text(owner), int(seq.seqtypid.into()), int(seq.seqstart),
                            int(seq.seqmin), int(seq.seqmax), int(seq.seqincrement), int(seq.seqcycle),
                            int(seq.seqcache), last.map_or(ScalarValue::NULL, int),
                        ]);
                    }
                }
                (Tables, "r" | "p") => rows.push(vec![
                    ns,
                    name,
                    text(self.user_name(c.relowner)?),
                    ScalarValue::NULL,
                    ScalarValue::bigint(c.relhasindex),
                    ScalarValue::bigint(c.relhasrules),
                    ScalarValue::bigint(c.relhastriggers),
                    ScalarValue::bigint(c.relrowsecurity),
                ]),
                (Views, "v") => rows.push(vec![
                    ns,
                    name,
                    text(self.user_name(c.relowner)?),
                    self.view_sql(c.oid, false)?.map_or(ScalarValue::NULL, text),
                ]),
                (Indexes, "i" | "I") => {
                    let index = reader.require::<IndexEntry>(c.oid)?;
                    let base = reader.require::<Class>(index.indrelid)?;
                    let sql = self
                        .index_definition(c.oid, 0, false)?
                        .ok_or(Error::InvalidCatalog)?;
                    rows.push(vec![ns, text(base.relname), name, ScalarValue::NULL, text(sql)]);
                }
                (InfoTablePrivileges, "r" | "v" | "f" | "p") => {
                    use sql_types::postgres::acl::Privileges as P;
                    for grant in reader.relation_grants(&c)? {
                        let public = grant.grantee.is_empty();
                        let grantee = if public { Oid::INVALID } else { reader.role_id(&grant.grantee)? };
                        if !public && !reader.role_privilege(role, reader.role_id(&grant.grantor)?, "USAGE")?
                            && !reader.role_privilege(role, grantee, "USAGE")? {
                            continue;
                        }
                        let owner = !public && reader.role_privilege(grantee, c.relowner, "USAGE")?;
                        let recipient = if public { "PUBLIC" } else { &grant.grantee };
                        for (mode, label) in [
                            (P::INSERT, "INSERT"), (P::SELECT, "SELECT"), (P::UPDATE, "UPDATE"),
                            (P::DELETE, "DELETE"), (P::TRUNCATE, "TRUNCATE"),
                            (P::REFERENCES, "REFERENCES"), (P::TRIGGER, "TRIGGER"),
                        ] {
                            if grant.rights.contains(mode) {
                                rows.push(vec![text(&grant.grantor), text(recipient), database.clone(), ns.clone(),
                                    name.clone(), text(label), yes_no(owner || grant.options.contains(mode)),
                                    yes_no(mode == P::SELECT)]);
                            }
                        }
                    }
                }
                (InfoTables, "r" | "p" | "v") => {
                    let capabilities = writes.get(reader, &c)?;
                    rows.push(vec![
                        database.clone(), ns, name,
                        text(if kind == "v" { "VIEW" } else { "BASE TABLE" }),
                        yes_no(capabilities.events.inserts()),
                    ]);
                }
                (InfoTriggers, "r" | "p" | "v") if c.relhastriggers != 0 && self.path.can_access(&schema.nspname) => {
                    self.trigger_rows(&c, role, &database, &ns, &mut rows)?;
                }
                (InfoViews, "v") => {
                    let capabilities = writes.get(reader, &c)?;
                    rows.push(vec![
                        database.clone(), ns, name,
                        self.view_sql(c.oid, false)?.map_or(ScalarValue::NULL, text),
                        // information_schema matches the literal entries in pg_class.reloptions.
                        text(match c.view_check_value() {
                            Some("local") => "LOCAL",
                            Some("cascaded") => "CASCADED",
                            _ => "NONE",
                        }),
                        yes_no(capabilities.events.updatable()),
                        yes_no(capabilities.events.inserts()),
                        yes_no(capabilities.triggers.updates()),
                        yes_no(capabilities.triggers.deletes()),
                        yes_no(capabilities.triggers.inserts()),
                    ]);
                }
                (InfoColumnColumnUsage, "r" | "p") => {
                    if c.oid < Oid(FIRST) || !self.has_role_id(role, c.relowner, "USAGE")? {
                        continue;
                    }
                    let attrs = reader.attributes(c.oid)?;
                    for generated in attrs.iter().filter(|a| a.attisdropped == 0 && !a.attgenerated.is_empty()) {
                        let default = reader.attribute_default(c.oid, generated.attnum)?;
                        // The default also depends on its own target. Only other
                        // columns referenced by the generation expression count.
                        let sources: std::collections::BTreeSet<_> = reader
                            .outgoing(ObjectAddress::default_expr(default.oid))?
                            .into_iter()
                            .filter(|d| d.refclassid == Class::DEF.oid && d.refobjid == c.oid)
                            .map(|d| d.refobjsubid)
                            .collect();
                        for source in &attrs {
                            if source.attisdropped == 0 && source.attnum != generated.attnum
                                && sources.contains(&source.attnum)
                            {
                                rows.push(vec![
                                    database.clone(), ns.clone(), name.clone(),
                                    text(&source.attname), text(&generated.attname),
                                ]);
                            }
                        }
                    }
                }
                (InfoColumns, "r" | "p" | "v") => {
                    let capabilities = writes.get(reader, &c)?;
                    for a in reader.attributes(c.oid)? {
                        if a.attisdropped != 0 {
                            continue;
                        }
                        let (ty, data_type, udt_schema, udt_name) = match Oid::as_builtin(a.atttypid) {
                            Some(ty) => (ty, text(ty.display_name()), text("pg_catalog"), text(ty.name())),
                            None => {
                                let ty = reader.require::<TypeDefinition>(a.atttypid)?;
                                let ns = reader.require::<Namespace>(ty.typnamespace)?;
                                (Oid::RECORD, text("USER-DEFINED"), text(ns.nspname), text(ty.typname))
                            }
                        };
                        let expression = if a.atthasdef != 0 {
                            let d = reader
                                .lookup::<DefaultExpr>(Oid(2656), &pair(c.oid, a.attnum))?
                                .ok_or(Error::InvalidCatalog)?;
                            self.expression_definition(&d.adbin, c.oid, false)?
                                .map_or(ScalarValue::NULL, text)
                        } else {
                            ScalarValue::NULL
                        };
                        let (default, generation) = if a.attgenerated.is_empty() {
                            (expression, ScalarValue::NULL)
                        } else {
                            (ScalarValue::NULL, expression)
                        };
                        let identity = if a.attidentity.is_empty() {
                            None
                        } else {
                            let kind = catalog_types::column_history::ColumnKind::Signed(
                                ty.sql_type().integer_width().ok_or(Error::InvalidCatalog)?);
                            Some(reader.identity(&a, kind)?)
                        };
                        let option = |get: fn(catalog_types::column_history::SequenceOptions) -> i64| {
                            identity.as_ref().map_or(ScalarValue::NULL, |id| text(get(id.options).to_string()))
                        };
                        let m = a.atttypmod;
                        let length = match ty {
                            Oid::VARCHAR | Oid::BPCHAR if m >= 4 => ScalarValue::bigint(m - 4),
                            _ => ScalarValue::NULL,
                        };
                        let (precision, scale) = match ty {
                            Oid::INT2 | Oid::INT4 | Oid::INT8 => {
                                (ScalarValue::bigint(i64::from(ty.len_bytes()) * 8), ScalarValue::bigint(0))
                            }
                            Oid::FLOAT4 => (ScalarValue::bigint(24), ScalarValue::NULL),
                            Oid::FLOAT8 => (ScalarValue::bigint(53), ScalarValue::NULL),
                            Oid::NUMERIC if m >= 4 => (
                                ScalarValue::bigint((m - 4) >> 16),
                                ScalarValue::bigint((((m - 4) & 2047) ^ 1024) - 1024),
                            ),
                            _ => (ScalarValue::NULL, ScalarValue::NULL),
                        };
                        rows.push(vec![
                            database.clone(),
                            ns.clone(),
                            name.clone(),
                            text(a.attname),
                            ScalarValue::bigint(a.attnum),
                            default,
                            text(if a.attnotnull != 0 { "NO" } else { "YES" }),
                            data_type,
                            length,
                            precision,
                            scale,
                            database.clone(),
                            udt_schema,
                            udt_name,
                            text(if a.attidentity.is_empty() { "NO" } else { "YES" }),
                            identity.as_ref().map_or(ScalarValue::NULL, |id| text(if id.always { "ALWAYS" } else { "BY DEFAULT" })),
                            option(|s| s.start), option(|s| s.increment), option(|s| s.max), option(|s| s.min),
                            text(if identity.is_some_and(|id| id.options.cycle) { "YES" } else { "NO" }),
                            text(if a.attgenerated.is_empty() { "NEVER" } else { "ALWAYS" }),
                            generation,
                            yes_no(capabilities.column(a.attnum as u64).updatable()),
                        ]);
                    }
                }
                (Settings | FileSettings, _) => return Err(Error::WrongObjectType),
                _ => {}
            }
        }
        Ok(rows)
    }
}
