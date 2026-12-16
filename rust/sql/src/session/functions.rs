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

use super::{system_view, Access, Key, Session, SessionSettings};
use row_data::Value;
use sql_error::{Diagnostic, SqlState};
use sql_types::postgres::routines::SessionFunction;
use std::cell::{OnceCell, RefCell};

mod json;

fn decode(bytes: &[u8]) -> error::Result<&str> {
    std::str::from_utf8(bytes).map_err(|_| sql_error::invalid_row())
}

fn quote_value(value: &str) -> String {
    let escaped = value.replace('\'', "''");
    if escaped.contains('\\') {
        format!("E'{}'", escaped.replace('\\', "\\\\"))
    } else {
        format!("'{escaped}'")
    }
}

fn format_sql(pattern: &str, args: &[Option<String>]) -> error::Result<String> {
    let mut chars = pattern.chars();
    let mut args = args.iter();
    let mut out = String::new();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let kind = chars.next();
        if kind == Some('%') {
            out.push('%');
            continue;
        }
        let arg = args.next().ok_or_else(|| Diagnostic::error(
            SqlState::INVALID_PARAMETER_VALUE, "too few arguments for format()",
        ))?;
        match (kind, arg) {
            (Some('s'), value) => out.push_str(value.as_deref().unwrap_or("")),
            (Some('I'), Some(name)) => out.push_str(&sql_types::postgres::identifier::quote(name.clone())),
            (Some('L'), Some(value)) => out.push_str(&quote_value(value)),
            (Some('L'), None) => out.push_str("NULL"),
            _ => return Err(Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, "invalid format argument").into()),
        }
    }
    Ok(out)
}

fn backend_ids(array: &str) -> error::Result<Vec<u32>> {
    let items = array
        .trim()
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .ok_or_else(|| {
            error::Error::from(sql_error::Diagnostic::error(
                sql_error::SqlState::INVALID_TEXT_REPRESENTATION,
                "invalid input syntax for integer",
            ))
        })?;
    if items.trim().is_empty() {
        return Ok(Vec::new());
    }
    items
        .split(',')
        .map(|id| {
            id.trim().parse::<i32>().map(|id| id as u32).map_err(|_| {
                error::Error::from(sql_error::Diagnostic::error(
                    sql_error::SqlState::INVALID_TEXT_REPRESENTATION,
                    "invalid input syntax for integer",
                ))
            })
        })
        .collect()
}

fn size_pretty(bytes: i64) -> String {
    let mut size = bytes.unsigned_abs();
    if size < 10 * 1024 {
        return format!("{bytes} bytes");
    }
    // Keep one extra bit for rounding at the selected unit.
    let sign = if bytes < 0 { "-" } else { "" };
    size >>= 9;
    for unit in ["kB", "MB", "GB", "TB", "PB"] {
        if size < 20 * 1024 - 1 || unit == "PB" {
            return format!("{sign}{} {unit}", size.div_ceil(2));
        }
        size >>= 10;
    }
    unreachable!()
}

// Each execution attempt owns its changes, including retries after a write
// conflict. Only a successful statement publishes changes to the session.
pub(super) struct Calls<'a> {
    session: &'a Session,
    access: &'a Access<'a>,
    pending: RefCell<Option<Box<SessionSettings>>>,
    schema: RefCell<Option<Value>>,
    config: OnceCell<std::sync::Arc<variables::instance::Snapshot>>,
}

impl<'a> Calls<'a> {
    pub(super) fn new(session: &'a Session, access: &'a Access<'a>) -> Self {
        Self {
            session,
            access,
            pending: RefCell::default(),
            schema: RefCell::default(),
            config: OnceCell::new(),
        }
    }

    pub(super) fn evaluate<T>(
        &self,
        run: impl FnOnce(scalar::EvalContext<'_>) -> error::Result<T>,
    ) -> error::Result<T> {
        let zone = crate::temporal::StatementClock::new(self.session.time_zone());
        self.access.evaluate(self.session.transaction_timestamp, |_, eval| {
            run(scalar::EvalContext { functions: Some(self), notice: Some(&|message| self.session.function_notice(message)), time_zone: Some(&zone), ..eval })
        })
    }

    pub(super) fn changes(self) -> Option<Box<SessionSettings>> {
        self.pending.into_inner()
    }

    fn setting(&self, key: Key, settings: &SessionSettings) -> Value {
        let snapshot = self.config.get_or_init(|| self.session.config.snapshot());
        let value =
            Session::effective_parameter(key, &snapshot.effective, settings, self.access.owner);
        system_view::text(key.show(&value))
    }

    fn invoke(&self, function: SessionFunction, arguments: &[Value]) -> error::Result<Value> {
        use SessionFunction::*;
        use sql_types::postgres::Oid;
        use system_view::text;
        match (function, arguments) {
            (ObjectName(kind), [Value::Signed(id)]) =>
                Ok(text(self.access.resolver()?.object_name(kind, Oid(*id as u32))?)),
            (ObjectId(_) | ToRegclass | ToRegnamespace, [Value::Text(raw, _)]) => {
                let raw = std::str::from_utf8(raw).map_err(|_| sql_error::invalid_row())?.trim();
                if let ObjectId(_) = function {
                    if raw == "-" { return Ok(Value::Signed(0)); }
                    if let Ok(n) = raw.parse::<u32>() { return Ok(Value::Signed(n.into())); }
                }
                let Some((schema, name)) = parser::postgres_object_name(raw) else {
                    return if matches!(function, ObjectId(_)) { Err(sql_error::syntax()) } else { Ok(Value::Null) };
                };
                let resolver = self.access.resolver()?;
                if matches!(function, ObjectId(sql_types::postgres::Builtin::Regproc)) {
                    return match resolver.procedure_oids(schema.as_deref(), &name)?.as_slice() {
                        [id] => Ok(Value::Signed((*id).into())),
                        [] => Err(Diagnostic::error(SqlState::UNDEFINED_FUNCTION,
                            format!("function \"{raw}\" does not exist")).into()),
                        _ => Err(Diagnostic::error(SqlState::AMBIGUOUS_FUNCTION,
                            format!("more than one function named \"{raw}\"")).into()),
                    };
                }
                let namespace = matches!(function, ObjectId(sql_types::postgres::Builtin::Regnamespace) | ToRegnamespace);
                let id = if namespace {
                    if schema.is_some() { None } else { resolver.namespace_oid(&name)? }
                } else {
                    resolver.relation(catalog::TableName { schema: schema.as_deref().unwrap_or_default(), table: &name })?
                        .map(|r| r.oid())
                };
                if id.is_none() && matches!(function, ObjectId(_)) {
                    let (code, kind) = if namespace { (SqlState::INVALID_SCHEMA_NAME, "schema") }
                        else { (SqlState::UNDEFINED_TABLE, "relation") };
                    return Err(Diagnostic::error(code, format!("{kind} \"{raw}\" does not exist")).into());
                }
                Ok(id.map_or(Value::Null, |id| Value::Signed(id.into())))
            }
            (PartitionKey, [Value::Signed(id)]) =>
                Ok(self.access.resolver()?.partition_key(Oid(*id as u32))?.map_or(Value::Null, text)),
            (PartitionConstraint, [Value::Signed(id)]) =>
                Ok(self.access.resolver()?.partition_constraint(Oid(*id as u32))?.map_or(Value::Null, text)),
            (PartitionRoot, [Value::Signed(id)]) =>
                Ok(self.access.resolver()?.ancestors(Oid(*id as u32))?.last()
                    .map_or(Value::Null, |oid| Value::Signed((*oid).into()))),
            (StatisticsColumns, [Value::Signed(id)]) =>
                Ok(self.access.resolver()?.statistics_columns(Oid(*id as u32))?.map_or(Value::Null, text)),
            (Publishable, [Value::Signed(id)]) =>
                Ok(self.access.resolver()?.publishable(Oid(*id as u32))?
                    .map_or(Value::Null, |v| Value::Signed(v.into()))),
            (Version, []) => Ok(text("PostgreSQL 19.0 (seekdb)")),
            (Database, []) => Ok(text(self.session.instance.connection.as_ref()
                .ok_or_else(sql_error::invalid_row)?.name())),
            (User, []) => Ok(text(self.session.settings.current_user())),
            (SessionUser, []) => Ok(text(self.session.settings.session_user())),
            (UserById, [Value::Signed(oid)]) =>
                Ok(text(self.access.resolver()?.user_name(Oid(*oid as u32))?)),
            (CurrentSchemas, [Value::Signed(implicit)]) => {
                let names = self.access.resolver()?.current_schemas(*implicit != 0)?;
                Ok(scalar::text_array(names.into_iter().map(Some).collect()))
            }
            (Block { oid, .. }, args) => self.session.call_block(self.access, oid, args),
            (ToJson(Some(ty)), [value]) => self.to_json(value, ty).map(text),
            (TrimLeft | TrimRight | TrimBoth, [Value::Text(input, _), rest @ ..]) => {
                let input = std::str::from_utf8(input).map_err(|_| sql_error::invalid_row())?;
                let chars = match rest {
                    [] => " ",
                    [Value::Text(bytes, _)] => std::str::from_utf8(bytes).map_err(|_| sql_error::invalid_row())?,
                    _ => return Err(sql_error::invalid_row()),
                };
                let remove = |c: char| chars.contains(c);
                Ok(text(match function {
                    TrimLeft => input.trim_start_matches(remove),
                    TrimRight => input.trim_end_matches(remove),
                    _ => input.trim_matches(remove),
                }))
            }
            (StartsWith, [Value::Text(input, _), Value::Text(prefix, _)]) =>
                Ok(Value::Signed(i64::from(input.starts_with(prefix)))),
            (Replace, [Value::Text(input, _), Value::Text(from, _), Value::Text(to, _)]) => {
                let decode = |v| std::str::from_utf8(v).map_err(|_| sql_error::invalid_row());
                let (input, from, to) = (decode(input)?, decode(from)?, decode(to)?);
                Ok(text(if from.is_empty() { input.to_owned() } else { input.replace(from, to) }))
            }
            (FunctionDefinition, [Value::Signed(id)]) => Ok(self.access.resolver()?
                .function_sql(Oid(*id as u32))?.map_or(Value::Null, text)),
            (QuoteLiteral, [Value::Text(s, _)]) => Ok(text(quote_value(decode(s)?))),
            (ConcatWs, [Value::Null, ..]) | (Format, [Value::Null, ..]) => Ok(Value::Null),
            (ConcatWs, [Value::Text(separator, _), values @ ..]) => {
                let mut parts = Vec::new();
                for value in values {
                    if let Value::Text(s, _) = value { parts.push(decode(s)?); }
                }
                Ok(text(parts.join(decode(separator)?)))
            }
            (Format, [Value::Text(pattern, _), values @ ..]) => {
                let mut args = Vec::new();
                for value in values {
                    args.push(match value {
                        Value::Null => None,
                        Value::Text(s, _) => Some(decode(s)?.to_owned()),
                        Value::Signed(id) => Some(self.access.resolver()?
                            .object_name(sql_types::postgres::Builtin::Regclass, Oid(*id as u32))?),
                        _ => return Err(sql_error::invalid_row()),
                    });
                }
                Ok(text(format_sql(decode(pattern)?, &args)?))
            }
            (CatalogVisible(class), [Value::Signed(id)]) => {
                let visible = self.access.resolver()?.catalog_visible(class, Oid(*id as u32))?;
                Ok(visible.map_or(Value::Null, |v| Value::Signed(v.into())))
            }
            (SharedDescription, [Value::Signed(id), Value::Text(class, _)]) => {
                let class = std::str::from_utf8(class).map_err(|_| sql_error::invalid_row())?;
                Ok(self.access.resolver()?.shared_description(Oid(*id as u32), class)?.map_or(Value::Null, text))
            }
            (TablespaceLocation, [Value::Signed(oid)]) => Ok(self.access.resolver()?
                .tablespace_location(Oid(*oid as u32))?.map_or(Value::Null, text)),
            (TablespaceSize, [Value::Signed(oid)]) => Ok(self.access.resolver()?
                .tablespace_size(Oid(*oid as u32))?.map_or(Value::Null, |v| Value::Signed(v as i64))),
            (DatabaseSize, [Value::Text(name, _)]) => {
                let name = std::str::from_utf8(name).map_err(|_| sql_error::invalid_row())?;
                Ok(Value::Signed(self.access.resolver()?.database_size(name)? as i64))
            }
            (DatabasePrivilege, [Value::Text(name, _), Value::Text(privilege, _)]) => {
                let name = std::str::from_utf8(name).map_err(|_| sql_error::invalid_row())?;
                let privilege = std::str::from_utf8(privilege).map_err(|_| sql_error::invalid_row())?;
                let granted = self.access.resolver()?.database_privilege(self.session.settings.current_user(), name, privilege)?;
                Ok(Value::Signed(granted.into()))
            }
            (HasRole, [Value::Text(role, _), Value::Text(privilege, _)]) => {
                let user = self.session.settings.current_user();
                let granted = self.access.resolver()?.has_role(user, decode(role)?, decode(privilege)?)?;
                Ok(Value::Signed(granted.into()))
            }
            (DatabaseEncoding, []) => Ok(text("UTF8")),
            (EncodingId, [Value::Text(name, _)]) => {
                let name = std::str::from_utf8(name).map_err(|_| sql_error::invalid_row())?;
                Ok(Value::Signed(match name.to_ascii_uppercase().as_str() {
                    "SQL_ASCII" => 0, "UTF8" | "UTF-8" | "UNICODE" => 6, "LATIN1" => 8, _ => -1,
                }))
            }
            (RemoveTextElement, [Value::Null, _]) => Ok(Value::Null),
            (RemoveTextElement, [Value::Text(array, _), item]) => {
                use sql_types::postgres::{Array, Builtin};
                let item = match item {
                    Value::Text(value, _) => Some(decode(value)?),
                    Value::Null => None,
                    _ => return Err(sql_error::invalid_row()),
                };
                let mut values = Array::parse(decode(array)?, Builtin::TextArray).ok_or_else(sql_error::invalid_row)?;
                values.elements.retain(|v| v.as_deref() != item);
                Ok(text(values.to_string()))
            }
            (EncodingName, [Value::Signed(code)]) => Ok(text(match code {
                0 => "SQL_ASCII", 6 => "UTF8", _ => "",
            })),
            (SizePretty, [Value::Decimal(bytes)]) => {
                let bytes = bytes.truncated_coefficient_i64(0).ok_or_else(sql_error::invalid_row)?;
                Ok(text(size_pretty(bytes)))
            }
            (SizePretty, [Value::Signed(bytes)]) => Ok(text(size_pretty(*bytes))),
            (RelationFilenode, [Value::Signed(id)]) => Ok(self.access.resolver()?
                .relation_filenode(Oid(*id as u32))?
                .map_or(Value::Null, |node| Value::Signed(node.into()))),
            (FilenodeRelation, [Value::Signed(space), Value::Signed(node)]) => Ok(self.access.resolver()?
                .filenode_relation(Oid(*space as u32), Oid(*node as u32))?
                .map_or(Value::Null, |relation| Value::Signed(relation.into()))),
            (TableSize, [Value::Signed(id)]) => Ok(self.access.resolver()?.table_size(Oid(*id as u32))?
                .map_or(Value::Null, |bytes| Value::Signed(bytes as i64))),
            (RuleDefinition, [Value::Signed(id), rest @ ..]) => {
                let pretty = matches!(rest, [Value::Signed(1)]);
                Ok(self.access.resolver()?.rule_sql(Oid(*id as u32), pretty)?.map_or(Value::Null, text))
            }
            (ObjectDescription, [Value::Signed(id), rest @ ..]) => {
                let class = match rest {
                    [Value::Text(name, _)] => Some(std::str::from_utf8(name).map_err(|_| sql_error::invalid_row())?),
                    _ => None,
                };
                Ok(self.access.resolver()?.description(Oid(*id as u32), class, 0)?.map_or(Value::Null, text))
            }
            (ColumnDescription, [Value::Signed(id), Value::Signed(n)]) =>
                Ok(self.access.resolver()?.description(Oid(*id as u32), Some("pg_class"), *n)?.map_or(Value::Null, text)),
            (FunctionArguments, [Value::Signed(id)]) =>
                Ok(self.access.resolver()?.function_arguments(Oid(*id as u32))?.map_or(Value::Null, text)),
            (FunctionResult, [Value::Signed(id)]) =>
                Ok(self.access.resolver()?.function_result(Oid(*id as u32))?.map_or(Value::Null, text)),
            (TableVisible | FunctionVisible | TypeVisible, [Value::Signed(oid)]) => {
                let resolver = self.access.resolver()?;
                let oid = Oid(*oid as u32);
                let visible = match function {
                    TableVisible => resolver.table_visible(oid)?,
                    FunctionVisible => resolver.function_visible(oid)?,
                    _ => resolver.type_visible(oid)?,
                };
                Ok(visible.map_or(Value::Null, |v| Value::Signed(v.into())))
            }
            (IndexDef, [Value::Signed(oid), rest @ ..]) => {
                let column = match rest.first() { Some(Value::Signed(n)) => *n, _ => 0 };
                Ok(self.access.resolver()?.index_definition(Oid(*oid as u32), column, matches!(rest.get(1), Some(Value::Signed(1))))?
                    .map_or(Value::Null, text))
            }
            (TriggerDef, [Value::Signed(oid), rest @ ..]) =>
                Ok(self.access.resolver()?.trigger_definition(
                    Oid(*oid as u32), matches!(rest.first(), Some(Value::Signed(1))),
                )?.map_or(Value::Null, text)),
            (ConstraintDef, [Value::Signed(oid), rest @ ..]) =>
                Ok(self.access.resolver()?.constraint_definition(
                    Oid(*oid as u32), matches!(rest.first(), Some(Value::Signed(1))),
                )?
                    .map_or(Value::Null, text)),
            (ExpressionDef, [Value::Text(node, _), Value::Signed(rel), ..]) => {
                let node = std::str::from_utf8(node).map_err(|_| sql_error::invalid_row())?;
                Ok(self.access.resolver()?.expression_definition(node, Oid(*rel as u32))?
                    .map_or(Value::Null, text))
            }
            (FormatType, [Value::Null, _]) => Ok(Value::Null),
            (FormatType, [Value::Signed(oid), m]) => {
                let typmod = match m {
                    Value::Signed(m) => Some(*m as i32),
                    Value::Null => None,
                    _ => return Err(sql_error::invalid_row()),
                };
                Ok(text(self.access.resolver()?.format_type(Oid(*oid as u32), typmod)?))
            }
            (CurrentSchema, []) => {
                if let Some(schema) = self.schema.borrow().as_ref() {
                    return Ok(schema.clone());
                }
                let pending = self.pending.borrow();
                let settings = pending.as_deref().unwrap_or(&self.session.settings);
                let path = catalog::SearchPath::new(settings.search_path(), settings.current_user()).with_temporary(self.session.temporary.get());
                let schema = self
                    .access
                    .resolver()?
                    .with_search_path(path)
                    .current_schema()?
                    .map_or(Value::Null, system_view::text);
                self.schema.replace(Some(schema.clone()));
                Ok(schema)
            }
            (EnumInput(oid), [Value::Text(raw, _)]) => {
                let resolver = self.access.resolver()?;
                let label = std::str::from_utf8(raw).map_err(|_| sql_error::invalid_row())?;
                let Some(numeric) = resolver.enum_position(oid, label)? else {
                    let name = resolver.format_type(oid, None)?;
                    return Err(Diagnostic::error(SqlState::INVALID_TEXT_REPRESENTATION,
                        format!(r#"invalid input value for enum {name}: "{label}""#)).into());
                };
                Ok(Value::EnumSetInner(std::sync::Arc::new(row_data::EnumSetInner {
                    kind: sql_types::EnumSetKind::Enum, numeric, label: raw.clone(),
                })))
            }
            (CurrentXactId, []) => {
                let tx = self.access.owner.ok_or(scalar::Error::MissingInput)?;
                Ok(Value::Signed(tx.id() as i64))
            }
            (BackendPid, []) => Ok(Value::Signed(self.session.client_id as i32 as i64)),
            (IsBlocked, [Value::Signed(pid), Value::Text(ids, _)]) => {
                let owners =
                    backend_ids(std::str::from_utf8(ids).map_err(|_| sql_error::invalid_row())?)?;
                let blocked = self
                    .access
                    .instance
                    .engine()
                    .client_is_blocked_by(*pid as u32, &owners);
                Ok(Value::Signed(blocked.into()))
            }
            (CurrentSetting, [Value::Text(name, _), ..]) => {
                let Some(key) = Key::named(name) else {
                    if matches!(arguments.get(1), Some(Value::Signed(1))) {
                        return Ok(Value::Null);
                    }
                    return Err(crate::diagnostic::unknown_variable());
                };
                let pending = self.pending.borrow();
                Ok(self.setting(key, pending.as_deref().unwrap_or(&self.session.settings)))
            }
            (SetConfig, [Value::Null, ..]) => Err(Diagnostic::error(
                SqlState::NULL_VALUE_NOT_ALLOWED,
                "SET requires parameter name",
            )
            .into()),
            (SetConfig, [Value::Text(name, _), value, local]) => {
                let key = Session::session_key(name)?;
                let mut pending = self.pending.borrow_mut();
                let settings =
                    pending.get_or_insert_with(|| Box::new(self.session.settings.clone()));
                let change = match value {
                    Value::Null => None,
                    Value::Text(bytes, _) => {
                        let text =
                            std::str::from_utf8(bytes).map_err(|_| sql_error::invalid_row())?;
                        Some(
                            settings
                                .parse(key, text)
                                .map_err(crate::diagnostic::configuration)?,
                        )
                    }
                    _ => return Err(sql_error::invalid_row()),
                };
                // A snapshot-only autocommit read has no engine transaction to
                // switch. Its read-only setting expires at statement end.
                if key == Key::TransactionReadOnly
                    && self.access.owner.is_none()
                    && change == Some(variables::Value::Bool(true))
                {
                    settings.assign(key, change, true, true);
                } else if matches!(
                    key,
                    Key::TransactionIsolation | Key::TransactionReadOnly | Key::Autocommit
                ) {
                    let snapshot = self.config.get_or_init(|| self.session.config.snapshot());
                    let current = Session::effective_parameter(
                        key,
                        &snapshot.effective,
                        settings,
                        self.access.owner,
                    );
                    if change.as_ref().unwrap_or_else(|| settings.reset_value(key))
                        != current.as_ref()
                    {
                        return Err(Diagnostic::error(
                            SqlState::ACTIVE_SQL_TRANSACTION,
                            "transaction mode must be set before the first query",
                        )
                        .into());
                    }
                } else {
                    settings.assign(key, change, matches!(local, Value::Signed(1)), true);
                    if key == Key::SearchPath {
                        self.schema.take();
                    }
                }
                Ok(self.setting(key, settings))
            }
            _ => Err(sql_error::invalid_row()),
        }
    }
}

impl scalar::SessionFunctions for Calls<'_> {
    fn call_set(
        &self,
        function: SessionFunction,
        arguments: &[Value],
    ) -> Result<Box<dyn Iterator<Item = Vec<Value>>>, scalar::Error> {
        match (function, arguments) {
            // This installation has no extension control files or loader.
            (SessionFunction::AvailableExtensions, []) => Ok(Box::new(std::iter::empty())),
            (SessionFunction::OptionsToTable, [Value::Text(raw, _)]) => {
                let raw = std::str::from_utf8(raw).map_err(|_| scalar::Error::InvalidText)?;
                let options = sql_types::postgres::decode_text_array(raw).ok_or(scalar::Error::InvalidText)?;
                let rows = options.into_iter().map(|option| {
                    let (name, value) = option.split_once('=').unwrap_or((&option, ""));
                    vec![system_view::text(name), system_view::text(value)]
                });
                Ok(Box::new(rows))
            }
            (SessionFunction::Unnest(ty), [Value::Text(raw, _)]) => {
                use sql_types::postgres::{Array, Builtin};
                let raw = std::str::from_utf8(raw).map_err(|_| scalar::Error::InvalidText)?;
                let array = Array::parse(raw, ty).ok_or(scalar::Error::InvalidText)?;
                let mut rows = Vec::with_capacity(array.elements.len());
                for element in array.elements {
                    let value = match element {
                        None => Value::Null,
                        Some(v) if matches!(ty.array_element(), Some(Builtin::Int2 | Builtin::Int4 | Builtin::Oid)) =>
                            Value::Signed(v.parse().map_err(|_| scalar::Error::InvalidText)?),
                        Some(v) => system_view::text(v),
                    };
                    rows.push(vec![value]);
                }
                Ok(Box::new(rows.into_iter()))
            }
            (SessionFunction::GenerateSeries, [Value::Signed(start), Value::Signed(end)]) =>
                Ok(Box::new((*start..=*end).map(|v| vec![Value::Signed(v)]))),
            (SessionFunction::PartitionTree, [Value::Signed(id)]) => {
                let rows = self.access.resolver().and_then(|r| Ok(r.partition_tree(sql_types::postgres::Oid(*id as u32))?))
                    .map_err(function_error)?;
                Ok(Box::new(rows.into_iter().map(|(id, parent, leaf, level)| vec![
                    Value::Signed(id.into()), parent.map_or(Value::Null, |oid| Value::Signed(oid.into())),
                    Value::Signed(leaf.into()), Value::Signed(level),
                ])))
            }
            (SessionFunction::PartitionAncestors, [Value::Signed(id)]) => {
                let rows = self
                    .access
                    .resolver()
                    .and_then(|resolver| Ok(resolver.ancestors(catalog::Oid(*id as u32))?))
                    .map_err(function_error)?;
                Ok(Box::new(rows.into_iter().map(|oid| vec![Value::Signed(oid.into())])))
            }
            _ => Err(scalar::Error::InvalidProgram),
        }
    }

    fn call(&self, function: SessionFunction, arguments: &[Value]) -> Result<Value, scalar::Error> {
        self.invoke(function, arguments).map_err(function_error)
    }
}

fn function_error(error: error::Error) -> scalar::Error {
    let report = crate::into_diagnostic(error).unwrap_or_else(|cause| {
        Diagnostic::error(SqlState::INTERNAL_ERROR, "session function failed").with_log_detail(cause.to_string())
    });
    scalar::Error::Function(Box::new(report))
}

impl Session {
    pub(super) fn publish_settings(&mut self, changes: Option<Box<SessionSettings>>) {
        if let Some(mut settings) = changes {
            if self.active.is_none() {
                settings.finish(true);
            }
            self.settings = *settings;
        }
    }
}
