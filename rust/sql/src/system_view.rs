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

use crate::SelectColumn;
use catalog::SystemView;
use catalog_types::{Column, ColumnVisibility};
use sql_types::{ColumnDesc, Oid, RowLayout};
use values::ScalarValue;
use variables::instance::Configuration;

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, atomic::{AtomicBool, Ordering}};
use std::time::Duration;

/// Keep the last statement after it finishes, including on error.
#[derive(Default)]
struct StatementStatus {
    active: bool,
    disabled: bool,
    query_id: Option<i64>,
    query: String,
}

pub(crate) struct BackendActivity {
    status: Mutex<StatementStatus>,
    copy: Mutex<Option<CopyStatus>>,
    pub(crate) sleeping: AtomicBool,
    pub(crate) terminate: Box<dyn Fn() + Send + Sync>,
}

#[derive(Default)]
struct CopyStatus {
    relation: u32,
    input: bool,
    file: bool,
    total: u64,
    bytes: u64,
    processed: u64,
    excluded: u64,
    skipped: u64,
}

/// A new attempt starts with empty counters. The final values stay visible
/// during AFTER triggers and are removed on every statement exit.
pub(crate) struct CopyActivity(Option<Arc<BackendActivity>>);

impl CopyActivity {
    pub(crate) fn start(
        backend: &Option<Arc<BackendActivity>>, relation: u32, input: bool, file: bool, total: u64,
    ) -> Self {
        if let Some(active) = backend {
            *active.copy.lock().unwrap() = Some(CopyStatus {
                relation, input, file, total, ..Default::default()
            });
        }
        Self(backend.clone())
    }

    pub(crate) fn advance(&self, bytes: usize, processed: u64, excluded: u64, skipped: u64) {
        if let Some(active) = &self.0 {
            if let Some(status) = active.copy.lock().unwrap().as_mut() {
                status.bytes += bytes as u64;
                status.processed += processed;
                status.excluded += excluded;
                status.skipped += skipped;
            }
        }
    }
}

impl Drop for CopyActivity {
    fn drop(&mut self) {
        if let Some(active) = &self.0 {
            *active.copy.lock().unwrap() = None;
        }
    }
}

pub(crate) struct QueryActivity(Arc<BackendActivity>);

impl BackendActivity {
    pub(crate) fn start(self: &Arc<Self>, query: &[u8], track: bool) -> QueryActivity {
        // PostgreSQL reserves one byte of track_activity_query_size for NUL.
        const LIMIT: usize = 1024 - 1;
        let mut status = self.status.lock().unwrap();
        status.query.clear();
        status.query_id = None;
        status.disabled = !track;
        status.active = track;
        if track {
            let prefix = String::from_utf8_lossy(&query[..query.len().min(LIMIT + 3)]);
            status.query.push_str(&prefix[..prefix.floor_char_boundary(LIMIT)]);
        }
        QueryActivity(self.clone())
    }
}

impl QueryActivity {
    pub(crate) fn identify(&self, id: i64) {
        self.0.status.lock().unwrap().query_id = Some(id);
    }
}

impl Drop for QueryActivity {
    fn drop(&mut self) {
        self.0.status.lock().unwrap().active = false;
    }
}

#[derive(Default)]
pub(crate) struct Backends {
    sessions: Mutex<BTreeMap<i32, Backend>>,
    exited: Condvar,
}

#[derive(Clone)]
struct Backend {
    database: (sql_types::postgres::Oid, String),
    user: sql_types::postgres::Oid,
    activity: Arc<BackendActivity>,
}

impl Backends {
    pub(crate) fn register(
        &self,
        pid: i32,
        connection: &catalog::Connection,
        settings: &variables::SessionSettings,
        terminate: impl Fn() + Send + Sync + 'static,
    ) -> Option<Arc<BackendActivity>> {
        let mut sessions = self.sessions.lock().unwrap();
        let std::collections::btree_map::Entry::Vacant(slot) = sessions.entry(pid) else { return None };
        let activity = Arc::new(BackendActivity {
            status: Mutex::default(),
            copy: Mutex::default(),
            sleeping: AtomicBool::default(),
            terminate: Box::new(terminate),
        });
        slot.insert(Backend {
            database: (connection.catalog().database_oid(), connection.name().to_owned()),
            user: sql_types::postgres::Oid(settings.session_role()),
            activity: activity.clone(),
        });
        Some(activity)
    }

    // Pin the same connection for authorization, signaling and waiting, even
    // if it disconnects and its logical PID is reused in the meantime.
    pub(crate) fn target(&self, pid: i32) -> Option<(sql_types::postgres::Oid, Arc<BackendActivity>)> {
        self.sessions.lock().unwrap().get(&pid).map(|backend| (backend.user, backend.activity.clone()))
    }

    pub(crate) fn wait_for_exit(&self, pid: i32, target: &Arc<BackendActivity>, timeout: Duration) -> bool {
        let (_sessions, result) = self.exited.wait_timeout_while(self.sessions.lock().unwrap(), timeout, |sessions| {
            sessions.get(&pid).is_some_and(|backend| Arc::ptr_eq(&backend.activity, target))
        }).unwrap();
        !result.timed_out()
    }

    pub(crate) fn remove(&self, pid: i32) {
        self.sessions.lock().unwrap().remove(&pid);
        self.exited.notify_all();
    }

    pub(crate) fn copy_rows(&self, settings: &variables::SessionSettings) -> Vec<Vec<ScalarValue>> {
        self.sessions.lock().unwrap().iter().filter_map(|(&pid, backend)| {
            let activity = backend.activity.copy.lock().unwrap();
            let status = activity.as_ref()?;
            let mut row = vec![ScalarValue::bigint(pid.into()), ScalarValue::bigint(backend.database.0.into()),
                text(&backend.database.1)];
            if settings.superuser() || settings.current_role() == backend.user.0 {
                row.push(ScalarValue::bigint(status.relation.into()));
                row.push(text(if status.input { "COPY FROM" } else { "COPY TO" }));
                row.push(text(if status.file { "FILE" } else { "PIPE" }));
                row.extend([status.bytes, status.total, status.processed, status.excluded, status.skipped]
                    .into_iter().map(|n| ScalarValue::bigint(n as i64)));
            } else {
                row.resize(11, ScalarValue::NULL);
            }
            Some(row)
        }).collect()
    }

    pub(crate) fn rows(
        &self,
        waiting: &BTreeMap<u32, engine::LockWaitKind>,
        settings: &variables::SessionSettings,
        resolver: catalog::Resolver<'_, '_>,
    ) -> error::Result<Vec<Vec<ScalarValue>>> {
        use engine::LockWaitKind;
        // Resolve login names in the query's catalog view without holding the registry lock.
        let sessions = self.sessions.lock().unwrap().clone();
        sessions.into_iter().map(|(pid, backend)| {
            let name = resolver.user_name(backend.user)?;
            let visible = settings.superuser() || settings.current_role() == backend.user.0;
            let status = backend.activity.status.lock().unwrap();
            let wait = if !visible {
                None
            } else if backend.activity.sleeping.load(Ordering::Relaxed) {
                Some(("Timeout", "PgSleep"))
            } else {
                waiting.get(&(pid as u32)).map(|kind| ("Lock", match kind {
                    LockWaitKind::Transaction => "transactionid",
                    LockWaitKind::Relation => "relation",
                    LockWaitKind::Object => "object",
                    LockWaitKind::Advisory => "advisory",
                }))
            };
            let state = if status.disabled { "disabled" } else if status.active { "active" } else { "idle" };
            Ok(vec![
                ScalarValue::bigint(backend.database.0.into()), text(&backend.database.1),
                ScalarValue::bigint(pid.into()), ScalarValue::bigint(backend.user.into()), text(name),
                wait.map_or(ScalarValue::NULL, |(kind, _)| text(kind)),
                wait.map_or(ScalarValue::NULL, |(_, event)| text(event)),
                if visible { text(state) } else { ScalarValue::NULL },
                status.query_id.filter(|_| visible).map_or(ScalarValue::NULL, ScalarValue::bigint),
                if visible { text(&status.query) } else { text("<insufficient privilege>") },
                text("client backend"),
            ])
        }).collect()
    }
}

pub(crate) fn columns(fields: &[(&str, Oid, bool)]) -> Vec<Column> {
    fields
        .iter()
        .enumerate()
        .map(|(slot, &(name, builtin, nullable))| Column {
            id: slot as u64 + 1,
            name: name.as_bytes().to_vec(),
            visibility: ColumnVisibility::Visible,
            not_null_for_read: !nullable,
            auto_increment: false,
            generated: false,
            column_type: ColumnDesc::new(SystemView::field_type(builtin), nullable),
            width: catalog_types::ColumnWidth::Default,
        })
        .collect()
}

pub(crate) fn layout(fields: &[(&str, Oid, bool)]) -> RowLayout {
    RowLayout::new(
        fields.iter().map(|&(_, oid, nullable)| ColumnDesc::new(SystemView::field_type(oid), nullable)).collect(),
    )
}

pub(crate) fn text(value: impl AsRef<[u8]>) -> ScalarValue {
    ScalarValue::binary(value.as_ref().into())
}

pub(crate) fn column(name: &[u8], ty: Oid) -> SelectColumn {
    SelectColumn {
        procedure_labels: None,
        display_length: None,
        computed: true,
        primary_key: false,
        descriptor: ColumnDesc {
            sql_type:ty.sql_type(),
            nullable: false,
        },
        schema: Vec::new(),
        table: Vec::new(),
        original_table: Vec::new(),
        name: name.to_vec(),
        original_name: Vec::new(),
    }
}

pub(crate) fn file_settings(config: &dyn Configuration) -> error::Result<Vec<Vec<ScalarValue>>> {
    let (path, entries) = config.file_settings()?;
    let path = path.to_string_lossy();
    Ok(entries
        .into_iter()
        .enumerate()
        .map(|(index, entry)| {
            vec![
                text(path.as_bytes()),
                ScalarValue::bigint(entry.line as i64),
                ScalarValue::bigint(index as i64 + 1),
                text(entry.name),
                entry.setting.map_or(ScalarValue::NULL, text),
                ScalarValue::bigint(i64::from(entry.applied)),
                entry.error.map_or(ScalarValue::NULL, text),
            ]
        })
        .collect())
}

pub(crate) fn definition(
    access: &crate::rows::Access<'_>,
    key: &ScalarValue,
    pretty: bool,
) -> Result<ScalarValue, physical_expr::Error> {
    let resolver = access.resolver().map_err(|_| physical_expr::Error::InvalidRow)?;
    let oid=match (key.as_i64(),key.as_bytes()){
        (Ok(Some(id)),_)=>Oid::try_from(id).map_err(|_|physical_expr::Error::InvalidRow)?,
        (_,Ok(Some(bytes)))=>{
            let (schema, table) = parser::postgres_object_name(
                std::str::from_utf8(bytes).map_err(|_| physical_expr::Error::InvalidText)?,
            )
            .ok_or(physical_expr::Error::InvalidText)?;
            let name = catalog::TableName {
                schema: schema.as_deref().unwrap_or(""),
                table: &table,
            };
            let Some(relation) = resolver
                .relation(name)
                .map_err(|_| physical_expr::Error::InvalidRow)?
            else {
                return Ok(ScalarValue::NULL);
            };
            relation.oid()
        }
        _ => return Err(physical_expr::Error::TypeMismatch),
    };
    Ok(resolver
        .view_sql(oid, pretty)
        .map_err(|_| physical_expr::Error::InvalidRow)?
        .map_or(ScalarValue::NULL, text))
}
