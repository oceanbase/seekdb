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
use row_data::Value::{self, Null, Signed};

fn text(input: impl AsRef<[u8]>) -> Value {
    let sql_types::SqlType::Varchar(ty) = Builtin::Text.value_type() else {
        unreachable!()
    };
    Value::Text(input.as_ref().into(), ty.text)
}

impl Resolver<'_, '_> {
    fn lock_rows(self) -> Result<Vec<Vec<Value>>> {
        use catalog_storage::ObjectLockMode::*;
        let mut rows = Vec::new();
        let snapshot = self.reader.snapshot.lock_activity()?;
        for (id, pid) in snapshot.owners {
            // SeekDB reserves a full transaction ID when it registers a
            // transaction. PG's xid is the low 32 bits of that identifier.
            let virtual_id = text(format!("{pid}/{}", id));
            for (kind, vxid, xid, fast) in [
                ("virtualxid", virtual_id.clone(), Null, 1),
                ("transactionid", Null, Signed(i64::from(id as u32)), 0),
            ] {
                rows.push(vec![
                    text(kind), Null, Null, Null, Null, vxid, xid, Null, Null, Null,
                    virtual_id.clone(), Signed(i64::from(pid as i32)), text("ExclusiveLock"),
                    Signed(1), Signed(fast), Null,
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
            let start = lock.waiting_since
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .and_then(|d| i64::try_from(d.as_micros()).ok())
                .map(|us| Value::Temporal(row_data::Temporal::DateTime(Some(us))))
                .unwrap_or(Null);
            rows.push(vec![
                text("relation"), Signed(database.0.into()), Signed(relation.into()),
                Null, Null, Null, Null, Null, Null, Null,
                text(format!("{}/{}", lock.client_id, lock.id)),
                Signed(i64::from(lock.client_id as i32)), text(mode),
                Signed(lock.waiting_since.is_none().into()), Signed(lock.fast_path.into()), start,
            ]);
        }
        Ok(rows)
    }

    pub fn metadata(self, view: SystemView) -> Result<Vec<Vec<Value>>> {
        use SystemView::*;
        let reader = self.reader;
        let mut rows = Vec::new();
        if view == Locks {
            return self.lock_rows();
        }
        // No column histograms are published to the catalog yet.
        if view == Stats { return Ok(rows); }
        if view == UserMappings {
            for mapping in reader.all::<UserMapping>()? {
                let server = reader.require::<ForeignServer>(mapping.umserver)?;
                let user = if mapping.umuser == Oid::INVALID {
                    "public".to_owned()
                } else {
                    self.user_name(mapping.umuser)?
                };
                rows.push(vec![
                    Signed(mapping.oid.into()), Signed(server.oid.into()), text(server.srvname),
                    Signed(mapping.umuser.into()), text(user), Null,
                ]);
            }
            return Ok(rows);
        }
        if view == Roles {
            for r in reader.all::<Role>()? {
                rows.push(vec![
                    text(r.rolname),
                    Signed(r.rolsuper),
                    Signed(1),
                    Signed(r.rolsuper),
                    Signed(r.rolsuper),
                    Signed(r.rolcanlogin),
                    Signed(0),
                    Signed(-1),
                    Null,
                    Signed(r.rolsuper),
                    Signed(r.oid.into()),
                ]);
            }
            return Ok(rows);
        }
        let database = text(reader.require::<Database>(Oid(reader.db.0))?.datname);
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
        for c in reader.all::<Class>()? {
            let kind = c.relkind.as_str();
            let schema = schemas
                .iter()
                .find(|n| n.oid == c.relnamespace)
                .ok_or(Error::InvalidCatalog)?;
            let ns = text(&schema.nspname);
            let name = text(&c.relname);
            match (view, kind) {
                (Tables, "r" | "p") => rows.push(vec![
                    ns,
                    name,
                    text(self.user_name(c.relowner)?),
                    Null,
                    Signed(c.relhasindex),
                    Signed(c.relhasrules),
                    Signed(c.relhastriggers),
                    Signed(c.relrowsecurity),
                ]),
                (Views, "v") => rows.push(vec![
                    ns,
                    name,
                    text(self.user_name(c.relowner)?),
                    self.view_sql(c.oid, false)?.map_or(Null, text),
                ]),
                (Indexes, "i" | "I") => {
                    let index = reader.require::<IndexEntry>(c.oid)?;
                    let base = reader.require::<Class>(index.indrelid)?;
                    let sql = self
                        .index_definition(c.oid, 0, false)?
                        .ok_or(Error::InvalidCatalog)?;
                    rows.push(vec![ns, text(base.relname), name, Null, text(sql)]);
                }
                (InfoTables, "r" | "p" | "v") => rows.push(vec![
                    database.clone(),
                    ns,
                    name,
                    text(if kind == "v" { "VIEW" } else { "BASE TABLE" }),
                ]),
                (InfoViews, "v") => rows.push(vec![
                    database.clone(),
                    ns,
                    name,
                    self.view_sql(c.oid, false)?.map_or(Null, text),
                ]),
                (InfoColumns, "r" | "p" | "v") => {
                    for a in reader.attributes(c.oid)? {
                        if a.attisdropped != 0 {
                            continue;
                        }
                        let (ty, data_type, udt_schema, udt_name) = match Builtin::from_oid(a.atttypid) {
                            Some(ty) => (ty, text(ty.display_name()), text("pg_catalog"), text(ty.name())),
                            None => {
                                let ty = reader.require::<Type>(a.atttypid)?;
                                let ns = reader.require::<Namespace>(ty.typnamespace)?;
                                (Builtin::Record, text("USER-DEFINED"), text(ns.nspname), text(ty.typname))
                            }
                        };
                        let default = if a.atthasdef != 0 && a.attgenerated.is_empty() {
                            let d = reader
                                .lookup::<DefaultExpr>(Oid(2656), &pair(c.oid, a.attnum))?
                                .ok_or(Error::InvalidCatalog)?;
                            self.expression_definition(&d.adbin, c.oid)?
                                .map_or(Null, text)
                        } else {
                            Null
                        };
                        let m = a.atttypmod;
                        let length = match ty {
                            Builtin::Varchar | Builtin::Bpchar if m >= 4 => Signed(m - 4),
                            _ => Null,
                        };
                        let (precision, scale) = match ty {
                            Builtin::Int2 | Builtin::Int4 | Builtin::Int8 => {
                                (Signed(i64::from(ty.len_bytes()) * 8), Signed(0))
                            }
                            Builtin::Float4 => (Signed(24), Null),
                            Builtin::Float8 => (Signed(53), Null),
                            Builtin::Numeric if m >= 4 => (
                                Signed((m - 4) >> 16),
                                Signed((((m - 4) & 2047) ^ 1024) - 1024),
                            ),
                            _ => (Null, Null),
                        };
                        rows.push(vec![
                            database.clone(),
                            ns.clone(),
                            name.clone(),
                            text(a.attname),
                            Signed(a.attnum),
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
                            text(if a.attgenerated.is_empty() { "NEVER" } else { "ALWAYS" }),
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
