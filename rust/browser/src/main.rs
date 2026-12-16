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

//! One browser worker owns one in-memory filesystem and one SQL session.
use serde_json::{json, Value};
use sql::{Reply, Session};
use sql_types::Oid;
use std::cell::RefCell;
use std::ffi::{c_char, CStr, CString};
use std::sync::Arc;
use values::ScalarValueView as Field;

fn main() {}

// The splitter can leave a comment after the last terminator. Ignore only
// complete comments so syntax errors still reach the SQL session.
fn is_empty_statement(mut text: &str) -> bool {
    loop {
        text = text.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ';');
        if let Some(line) = text.strip_prefix("--") {
            text = line.split_once('\n').map_or("", |(_, rest)| rest);
        } else if let Some(block) = text.strip_prefix("/*") {
            let Some((_, rest)) = block.split_once("*/") else {
                return false;
            };
            text = rest;
        } else {
            return text.is_empty();
        }
    }
}

struct Database {
    session: Session,
    transaction: bool,
    failed: bool,
}

impl Database {
    fn open() -> Result<Self, String> {
        let dir = sql::RowDirectory::open("rows".as_ref(), true)
            .map_err(|e| format!("row directory {e:?}"))?;
        let kv = kv::KVStore::open("metadata").map_err(|e| format!("metadata {e:?}"))?;
        let store = dir
            .start(kv_api::Store::new(kv))
            .map_err(|e| format!("store {e:?}"))?;
        store.initialize().map_err(|e| format!("catalog {e:?}"))?;
        let config =
            variables::instance::Config::open("etc/test.conf".as_ref(), Default::default())
                .map_err(|e| format!("settings {e}"))?;
        let mut session = Session::new(store, Arc::new(config), || false, 1);
        session
            .start(Some("test"))
            .map_err(|e| format!("session {e:?}"))?;
        Ok(Self {
            session,
            transaction: false,
            failed: false,
        })
    }

    fn execute(&mut self, text: &str) -> Value {
        let sql = text.as_bytes();
        let split = parser::split_sql(
            sql,
            parser::SqlMode::default(),
            false,
            parser::StackBounds {
                low: 0,
                high: usize::MAX,
            },
        );
        if split.failed && split.ends.is_empty() {
            return json!({"fatal":"Unable to split SQL within the parser stack limit"});
        }
        let mut start = 0;
        let mut results = Vec::new();
        for end in split.ends {
            let statement = &text[start..end];
            start = end;
            if is_empty_statement(statement) {
                continue;
            }
            let statement = statement.as_bytes();
            let mut columns = Vec::new();
            let mut rows = Vec::new();
            let mut count = 0;
            let mut bytes = 0;
            let reply = self
                .session
                .query(statement, None, self.failed, |fields, batch, names| {
                    if columns.is_empty() {
                        columns = fields
                            .iter()
                            .map(|c| String::from_utf8_lossy(&c.name).into_owned())
                            .collect();
                    }
                    count += batch.len();
                    for row in batch {
                        if rows.len() >= 1000 || bytes >= 4 * 1024 * 1024 {
                            break;
                        }
                        let mut cells = Vec::new();
                        for (v, c) in row.iter().zip(fields) {
                            let ty = c.descriptor.sql_type.base_type();
                            let oid = ty.oid();
                            let view = v.view(ty).map_err(|_| sql_error::invalid_row())?;
                            let cell = match view {
                                Field::Null(_) => {
                                    cells.push(None);
                                    continue;
                                }
                                Field::Signed { value, .. } => match oid {
                                    Oid::BOOL => {
                                        if value == 0 { "false" } else { "true" }.to_owned()
                                    }
                                    Oid::DATE => value
                                        .checked_mul(86400)
                                        .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
                                        .map(|v| v.date_naive().to_string())
                                        .unwrap_or_else(|| value.to_string()),
                                    Oid::TIMESTAMP | Oid::TIMESTAMPTZ => {
                                        chrono::DateTime::from_timestamp_micros(value)
                                            .map(|v| v.naive_utc().to_string())
                                            .unwrap_or_else(|| value.to_string())
                                    }
                                    Oid::REGCLASS
                                    | Oid::REGTYPE
                                    | Oid::REGNAMESPACE
                                    | Oid::REGPROC
                                    | Oid::REGPROCEDURE
                                    | Oid::REGOPERATOR => names.label(oid, value as u32)?,
                                    _ => value.to_string(),
                                },
                                Field::Float32 { value, .. } => value.to_string(),
                                Field::Float64 { value, .. } => value.to_string(),
                                Field::Decimal { value, .. } => value.to_sql_text(),
                                Field::Text { bytes, .. } => {
                                    String::from_utf8_lossy(bytes).into_owned()
                                }
                                Field::Binary { bytes, .. } => format!(
                                    "\\x{}",
                                    bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
                                ),
                                Field::NamedEnum { .. } => view
                                    .named_enum_label()
                                    .map_err(|_| sql_error::invalid_row())?
                                    .to_string(),
                            };
                            bytes += cell.len();
                            cells.push(Some(cell));
                        }
                        rows.push(cells);
                    }
                    Ok(())
                });
            let notices: Vec<_> = self.session.drain_notices().map(|n| n.message).collect();
            let (tag, affected) = match reply {
                Ok(Reply::Rows) => ("SELECT", Some(count as u64)),
                Ok(Reply::Command(tag, n)) => (tag, n),
                Ok(Reply::Deallocate(_) | Reply::DeallocateAll(_)) => ("DEALLOCATE", None),
                other => {
                    let message = match other {
                        Err(e) => match sql::into_diagnostic(e) {
                            Ok(d) => {
                                json!({"error":d.message,"code":d.state.code(),"detail":d.detail,"hint":d.hint,"position":d.position})
                            }
                            Err(e) => json!({"error":e.to_string()}),
                        },
                        _ => json!({"error":"COPY streaming is unavailable in the browser"}),
                    };
                    self.failed = self.transaction && !self.session.ended_transaction(statement);
                    self.transaction = self.failed;
                    if let Err(e) = self.session.abort_failed_scope() {
                        return json!({"fatal":format!("{e:?}")});
                    }
                    results.push(message);
                    break;
                }
            };
            match tag {
                "BEGIN" | "ROLLBACK TO" => {
                    self.transaction = true;
                    self.failed = false;
                }
                "COMMIT" | "ROLLBACK" => {
                    self.transaction = false;
                    self.failed = false;
                }
                _ => {}
            }
            results.push(
                json!({"tag":tag,"count":affected,"columns":columns,"rows":rows,"notices":notices}),
            );
        }
        json!({"results":results,"transaction":self.transaction,"failed":self.failed})
    }
}

thread_local! {
    static DATABASE: RefCell<Result<Database,String>> = RefCell::new(Database::open());
    static OUTPUT: RefCell<CString> = RefCell::default();
}

/// # Safety
/// Emscripten ccall supplies a NUL-terminated UTF-8 string. It copies the
/// returned string before the next invocation replaces our output buffer.
#[no_mangle]
pub unsafe extern "C" fn execute_sql(input: *const c_char) -> *const c_char {
    let text = unsafe { CStr::from_ptr(input) }.to_string_lossy();
    let value = DATABASE.with(|db| match db.borrow_mut().as_mut() {
        Ok(db) => db.execute(&text),
        Err(message) => json!({"fatal":message}),
    });
    OUTPUT.with(|out| {
        let mut buf = out.borrow_mut();
        *buf = CString::new(value.to_string()).unwrap();
        buf.as_ptr()
    })
}
