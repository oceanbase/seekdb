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
use sql_error::{Diagnostic, SqlState};
use sql_types::postgres::routines::SessionFunction;
use std::cell::{OnceCell, RefCell};
use values::ScalarValue;

mod json;
mod privilege;
mod sequence;

fn text_arg(value: &ScalarValue) -> error::Result<&str> {
    let bytes = value.as_bytes().map_err(scalar::Error::from)?.ok_or_else(sql_error::invalid_row)?;
    std::str::from_utf8(bytes).map_err(|_| sql_error::invalid_row())
}

fn oid_arg(value: &ScalarValue) -> error::Result<catalog::Oid> {
    let id = value.as_i64().map_err(scalar::Error::from)?.ok_or_else(sql_error::invalid_row)?;
    Ok(catalog::Oid(id as u32))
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
    checks: Option<&'a RefCell<crate::rows::DeferredChecks>>,
    schema: RefCell<Option<ScalarValue>>,
    // Scoped to this execution attempt and its catalog snapshot.
    domain_checks: RefCell<std::collections::BTreeMap<sql_types::postgres::Oid, Vec<catalog::Check>>>,
    record_fields: RefCell<std::collections::BTreeMap<sql_types::postgres::Oid, Vec<sql_types::SqlType>>>,
    config: OnceCell<std::sync::Arc<variables::instance::Snapshot>>,
}

impl<'a> Calls<'a> {
    pub(super) fn new(session: &'a Session, access: &'a Access<'a>) -> Self {
        Self {
            session,
            access,
            pending: RefCell::default(),
            checks: None,
            schema: RefCell::default(),
            domain_checks: RefCell::default(),
            record_fields: RefCell::default(),
            config: OnceCell::new(),
        }
    }

    pub(super) fn with_checks(mut self, checks: &'a RefCell<crate::rows::DeferredChecks>) -> Self {
        self.checks = Some(checks);
        self
    }

    pub(super) fn evaluate<T>(
        &self,
        run: impl FnOnce(scalar::EvalContext<'_>) -> error::Result<T>,
    ) -> error::Result<T> {
        let zone = crate::temporal::StatementClock::new(self.session.time_zone());
        self.access.evaluate(self.session.transaction_timestamp, &self.session.sequences, |_, eval| {
            run(scalar::EvalContext { functions: Some(self), notice: Some(&|message| self.session.function_notice(message)), time_zone: Some(&zone), ..eval })
        })
    }

    pub(super) fn changes(self) -> Option<Box<SessionSettings>> {
        self.pending.into_inner()
    }

    fn setting(&self, key: Key, settings: &SessionSettings) -> ScalarValue {
        let snapshot = self.config.get_or_init(|| self.session.config.snapshot());
        let value =
            Session::effective_parameter(key, &snapshot.effective, settings, self.access.owner);
        system_view::text(key.show(&value))
    }

    fn invoke(&self, function: SessionFunction, arguments: &[ScalarValue]) -> error::Result<ScalarValue> {
        use SessionFunction::*;
        use sql_types::postgres::Oid;
        use system_view::text;
        match (function, arguments) {
            (ObjectName(kind), [id]) =>{let id=id.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(text(self.access.resolver()?.object_name(kind, Oid(id as u32))?))
            }
            (ObjectId(_) | ToRegclass | ToRegnamespace | ToRegrole, [raw]) =>{let raw=raw.as_bytes().ok().flatten().ok_or_else(||sql_error::invalid_row())?;

                let raw = std::str::from_utf8(raw).map_err(|_| sql_error::invalid_row())?.trim();
                if matches!(function, ObjectId(_) | ToRegrole) {
                    if raw == "-" { return Ok(ScalarValue::bigint(0)); }
                    if let Ok(n) = raw.parse::<u32>() { return Ok(ScalarValue::bigint(n.into())); }
                }
                let Some((schema, name)) = parser::postgres_object_name(raw) else {
                    return if matches!(function, ObjectId(_)) { Err(sql_error::syntax()) } else { Ok(ScalarValue::NULL) };
                };
                let resolver = self.access.resolver()?;
                if matches!(function, ObjectId(sql_types::postgres::Oid::REGPROC)) {
                    return match resolver.procedure_oids(schema.as_deref(), &name)?.as_slice() {
                        [id] => Ok(ScalarValue::bigint((*id).into())),
                        [] => Err(Diagnostic::error(SqlState::UNDEFINED_FUNCTION,
                            format!("function \"{raw}\" does not exist")).into()),
                        _ => Err(Diagnostic::error(SqlState::AMBIGUOUS_FUNCTION,
                            format!("more than one function named \"{raw}\"")).into()),
                    };
                }
                if matches!(function, ObjectId(Oid::REGROLE) | ToRegrole) {
                    let id = if schema.is_some() { None } else { resolver.role_oid(&name)? };
                    if id.is_none() && matches!(function, ObjectId(_)) {
                        return Err(catalog::Error::MissingMember("role", name).into());
                    }
                    return Ok(id.map_or(ScalarValue::NULL, |id| ScalarValue::bigint(id.into())));
                }
                let namespace = matches!(function, ObjectId(sql_types::postgres::Oid::REGNAMESPACE) | ToRegnamespace);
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
                Ok(id.map_or(ScalarValue::NULL, |id| ScalarValue::bigint(id.into())))

            }
            (PartitionKey, [id]) =>{let id=id.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(self.access.resolver()?.partition_key(Oid(id as u32))?.map_or(ScalarValue::NULL, text))
            }
            (PartitionConstraint, [id]) =>{let id=id.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(self.access.resolver()?.partition_constraint(Oid(id as u32))?.map_or(ScalarValue::NULL, text))
            }
            (RelationIsUpdatable, [id, triggers]) => {
                let mask = self.access.resolver()?.relation_is_updatable(
                    oid_arg(id)?, triggers.as_i64() == Ok(Some(1)),
                )?;
                Ok(ScalarValue::bigint(mask.into()))
            }
            (ColumnIsUpdatable, [id, number, triggers]) => {
                let number = number.as_i64().ok().flatten().ok_or_else(sql_error::invalid_row)?;
                let granted = self.access.resolver()?.column_is_updatable(
                    oid_arg(id)?, number.try_into()?, triggers.as_i64() == Ok(Some(1)),
                )?;
                Ok(ScalarValue::boolean(granted))
            }
            (PartitionRoot, [id]) =>{let id=id.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(self.access.resolver()?.ancestors(Oid(id as u32))?.last()
                    .map_or(ScalarValue::NULL, |oid| ScalarValue::bigint((*oid).into())))
            }
            (StatisticsDefinition, [id]) => Ok(self.access.resolver()?.statistics_definition(oid_arg(id)?)?
                .map_or(ScalarValue::NULL, text)),
            (StatisticsExpressions, [id]) => Ok(self.access.resolver()?.statistics_expressions(oid_arg(id)?)?
                .map_or(ScalarValue::NULL, |values| scalar::text_array(values.into_iter().map(Some).collect()))),
            (StatisticsColumns, [id]) => Ok(self.access.resolver()?.statistics_columns(oid_arg(id)?)?
                .map_or(ScalarValue::NULL, text)),
            (Publishable, [id]) =>{let id=id.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(self.access.resolver()?.publishable(Oid(id as u32))?
                    .map_or(ScalarValue::NULL, |v| ScalarValue::bigint(v.into())))
            }
            (Version, []) => Ok(text("PostgreSQL 19.0 (seekdb)")),
            (Database, []) => Ok(text(self.session.instance.connection.as_ref()
                .ok_or_else(sql_error::invalid_row)?.name())),
            (User, []) => Ok(text(self.session.settings.current_user())),
            (SessionUser, []) => Ok(text(self.session.settings.session_user())),
            (UserById, [oid]) =>{let oid=oid.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(text(self.access.resolver()?.user_name(Oid(oid as u32))?))
            }
            (CurrentSchemas, [implicit]) =>{let implicit=implicit.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;

                let names = self.access.resolver()?.current_schemas(implicit != 0)?;
                Ok(scalar::text_array(names.into_iter().map(Some).collect()))

            }
            (Block { oid, .. }, args) => self.session.call_block(self.access, oid, args,
                self.checks.map(|queue| queue.borrow_mut()).as_deref_mut()),
            (ToJson(Some(ty)), [value]) => self.to_json(value, ty).map(text),
            (TrimLeft | TrimRight | TrimBoth, [input, rest @ ..]) =>{let input=input.as_bytes().ok().flatten().ok_or_else(||sql_error::invalid_row())?;

                let input = std::str::from_utf8(input).map_err(|_| sql_error::invalid_row())?;
                let chars = match rest {
                    [] => " ",
                    [bytes] => std::str::from_utf8(bytes.as_bytes().ok().flatten().ok_or_else(sql_error::invalid_row)?).map_err(|_| sql_error::invalid_row())?,
                    _ => return Err(sql_error::invalid_row()),
                };
                let remove = |c: char| chars.contains(c);
                Ok(text(match function {
                    TrimLeft => input.trim_start_matches(remove),
                    TrimRight => input.trim_end_matches(remove),
                    _ => input.trim_matches(remove),
                }))

            }
            (StartsWith, [input, prefix]) =>{let input=input.as_bytes().ok().flatten().ok_or_else(||sql_error::invalid_row())?;let prefix=prefix.as_bytes().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(ScalarValue::bigint(i64::from(input.starts_with(prefix))))
            }
            (Replace, [input, from, to]) =>{let input=input.as_bytes().ok().flatten().ok_or_else(||sql_error::invalid_row())?;let from=from.as_bytes().ok().flatten().ok_or_else(||sql_error::invalid_row())?;let to=to.as_bytes().ok().flatten().ok_or_else(||sql_error::invalid_row())?;

                let decode = |v| std::str::from_utf8(v).map_err(|_| sql_error::invalid_row());
                let (input, from, to) = (decode(input)?, decode(from)?, decode(to)?);
                Ok(text(if from.is_empty() { input.to_owned() } else { input.replace(from, to) }))

            }
            (FunctionDefinition, [id]) => Ok(self.access.resolver()?
                .function_sql(oid_arg(id)?)?.map_or(ScalarValue::NULL, text)),
            (QuoteLiteral, [value]) => Ok(text(quote_value(text_arg(value)?))),
            (ConcatWs | Format, [first, ..]) if first.is_null() => Ok(ScalarValue::NULL),
            (ConcatWs, [separator, values @ ..]) => {
                let parts = values.iter().filter(|v| !v.is_null()).map(text_arg)
                    .collect::<error::Result<Vec<_>>>()?;
                Ok(text(parts.join(text_arg(separator)?)))
            }
            (Format, [pattern, values @ ..]) => {
                let mut args = Vec::new();
                for value in values {
                    args.push(if value.is_null() {
                        None
                    } else if value.as_i64().is_ok() {
                        Some(self.access.resolver()?.object_name(Oid::REGCLASS, oid_arg(value)?)?)
                    } else {
                        Some(text_arg(value)?.to_owned())
                    });
                }
                Ok(text(format_sql(text_arg(pattern)?, &args)?))
            }
            (CatalogVisible(class), [id]) => {
                let visible = self.access.resolver()?.catalog_visible(class, oid_arg(id)?)?;
                Ok(visible.map_or(ScalarValue::NULL, |v| ScalarValue::bigint(v.into())))
            }
            (SharedDescription, [id, class]) => Ok(self.access.resolver()?
                .shared_description(oid_arg(id)?, text_arg(class)?)?.map_or(ScalarValue::NULL, text)),
            (TablespaceLocation, [id]) => Ok(self.access.resolver()?
                .tablespace_location(oid_arg(id)?)?.map_or(ScalarValue::NULL, text)),
            (TablespaceSize, [id]) => Ok(self.access.resolver()?
                .tablespace_size(oid_arg(id)?)?.map_or(ScalarValue::NULL, |v| ScalarValue::bigint(v as i64))),
            (DatabaseSize, [name]) =>
                Ok(ScalarValue::bigint(self.access.resolver()?.database_size(text_arg(name)?)? as i64)),
            (HasRole, [actors @ .., role, privilege]) => {
                let resolver = self.access.resolver()?;
                let resolve = |value: &ScalarValue| -> error::Result<Oid> {
                    if value.as_i64().is_ok() {
                        oid_arg(value)
                    } else {
                        Ok(resolver.role_id(text_arg(value)?)?)
                    }
                };
                let actor = match actors {
                    [] => Oid(self.session.settings.current_role()),
                    [user] => resolve(user)?,
                    _ => return Err(sql_error::invalid_row()),
                };
                let granted = resolver.has_role_id(actor, resolve(role)?, text_arg(privilege)?)?;
                Ok(ScalarValue::bigint(granted.into()))
            }
            (DatabaseEncoding, []) => Ok(text("UTF8")),
            (EncodingId, [name]) => Ok(ScalarValue::bigint(match text_arg(name)?.to_ascii_uppercase().as_str() {
                "SQL_ASCII" => 0, "UTF8" | "UTF-8" | "UNICODE" => 6, "LATIN1" => 8, _ => -1,
            })),
            (RemoveTextElement, [array, _]) if array.is_null() => Ok(ScalarValue::NULL),
            (RemoveTextElement, [array, item]) => {
                let item = (!item.is_null()).then(|| text_arg(item)).transpose()?;
                let mut values = sql_types::postgres::Array::parse(text_arg(array)?, Oid::TEXT_ARRAY)
                    .ok_or_else(sql_error::invalid_row)?;
                values.elements.retain(|v| v.as_deref() != item);
                Ok(text(values.to_string()))
            }
            (EncodingName, [code]) =>{let code=code.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(text(match code {
                0 => "SQL_ASCII", 6 => "UTF8", _ => "",
            }))
            }
            (SizePretty, [bytes]) => {
                let bytes = bytes.as_i64().ok().flatten().or_else(|| {
                    bytes.as_decimal().ok().flatten()?.truncated_coefficient_i64(0)
                }).ok_or_else(sql_error::invalid_row)?;
                Ok(text(size_pretty(bytes)))
            }
            (RelationFilenode, [id]) =>{let id=id.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(self.access.resolver()?
                .relation_filenode(Oid(id as u32))?
                .map_or(ScalarValue::NULL, |node| ScalarValue::bigint(node.into())))
            }
            (FilenodeRelation, [space, node]) =>{let space=space.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;let node=node.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(self.access.resolver()?
                .filenode_relation(Oid(space as u32), Oid(node as u32))?
                .map_or(ScalarValue::NULL, |relation| ScalarValue::bigint(relation.into())))
            }
            (TableSize, [id]) =>{let id=id.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(self.access.resolver()?.table_size(Oid(id as u32))?
                .map_or(ScalarValue::NULL, |bytes| ScalarValue::bigint(bytes as i64)))
            }
            (RuleDefinition, [id, rest @ ..]) =>{let id=id.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;

                let pretty = rest.len()==1 && rest[0].as_i64()==Ok(Some(1));
                Ok(self.access.resolver()?.rule_sql(Oid(id as u32), pretty)?.map_or(ScalarValue::NULL, text))

            }
            (ObjectDescription, [id, rest @ ..]) =>{let id=id.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;

                let class = match rest {
                    [name] => Some(std::str::from_utf8(name.as_bytes().ok().flatten().ok_or_else(sql_error::invalid_row)?).map_err(|_| sql_error::invalid_row())?),
                    _ => None,
                };
                Ok(self.access.resolver()?.description(Oid(id as u32), class, 0)?.map_or(ScalarValue::NULL, text))

            }
            (ColumnDescription, [id, n]) =>{let id=id.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;let n=n.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(self.access.resolver()?.description(Oid(id as u32), Some("pg_class"), n)?.map_or(ScalarValue::NULL, text))
            }
            (FunctionArguments, [id]) =>{let id=id.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(self.access.resolver()?.function_arguments(Oid(id as u32))?.map_or(ScalarValue::NULL, text))
            }
            (FunctionResult, [id]) =>{let id=id.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(self.access.resolver()?.function_result(Oid(id as u32))?.map_or(ScalarValue::NULL, text))
            }
            (TableVisible | FunctionVisible | TypeVisible, [oid]) =>{let oid=oid.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;

                let resolver = self.access.resolver()?;
                let oid = Oid(oid as u32);
                let visible = match function {
                    TableVisible => resolver.table_visible(oid)?,
                    FunctionVisible => resolver.function_visible(oid)?,
                    _ => resolver.type_visible(oid)?,
                };
                Ok(visible.map_or(ScalarValue::NULL, |v| ScalarValue::bigint(v.into())))

            }
            (IndexDef, [oid, rest @ ..]) =>{let oid=oid.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;

                let column=rest.first().and_then(|v|v.as_i64().ok().flatten()).unwrap_or_default();
                Ok(self.access.resolver()?.index_definition(Oid(oid as u32), column, rest.get(1).is_some_and(|v|v.as_i64()==Ok(Some(1))))?
                    .map_or(ScalarValue::NULL, text))

            }
            (TriggerDef, [oid, rest @ ..]) =>{let oid=oid.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(self.access.resolver()?.trigger_definition(
                    Oid(oid as u32), rest.first().is_some_and(|v|v.as_i64()==Ok(Some(1))),
                )?.map_or(ScalarValue::NULL, text))
            }
            (ConstraintDef, [oid, rest @ ..]) =>{let oid=oid.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(self.access.resolver()?.constraint_definition(
                    Oid(oid as u32), rest.first().is_some_and(|v|v.as_i64()==Ok(Some(1))),
                )?
                    .map_or(ScalarValue::NULL, text))
            }
            (ExpressionDef, [node, rel, rest @ ..]) =>{let node=node.as_bytes().ok().flatten().ok_or_else(||sql_error::invalid_row())?;let rel=rel.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;

                let node = std::str::from_utf8(node).map_err(|_| sql_error::invalid_row())?;
                let pretty = rest.first().is_some_and(|v| v.as_i64() == Ok(Some(1)));
                Ok(self.access.resolver()?.expression_definition(node, Oid(rel as u32), pretty)?
                    .map_or(ScalarValue::NULL, text))

            }
            (FormatType,[v,_]) if v.is_null()=> Ok(ScalarValue::NULL),
            (FormatType, [oid, m]) =>{let oid=oid.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;

                let typmod=m.as_i64().map_err(scalar::Error::from)?.map(|m|m as i32);
                Ok(text(self.access.resolver()?.format_type(Oid(oid as u32), typmod)?))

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
                    .map_or(ScalarValue::NULL, system_view::text);
                self.schema.replace(Some(schema.clone()));
                Ok(schema)
            }
            (DomainInput(oid), [value]) => {
                let mut cache = self.domain_checks.borrow_mut();
                let checks = match cache.entry(oid) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        entry.insert(self.access.resolver()?.domain_input_checks(oid)?)
                    }
                };
                for check in checks {
                    check.verify("", arguments, None)?;
                }
                Ok(value.clone())
            }
            (RecordInput(oid), [value]) => {
                if value.is_null() {
                    return Ok(ScalarValue::NULL);
                }
                let mut cache = self.record_fields.borrow_mut();
                let fields = match cache.entry(oid) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        let fields = self.access.resolver()?.composite_fields(oid)?;
                        entry.insert(fields.into_iter().map(|(_, ty)| ty).collect())
                    }
                };
                Ok(scalar::record::normalize(value, fields)?)
            }
            (EnumInput(oid), [raw]) =>{let raw=raw.as_bytes().ok().flatten().ok_or_else(||sql_error::invalid_row())?;

                let resolver = self.access.resolver()?;
                let label = std::str::from_utf8(raw).map_err(|_| sql_error::invalid_row())?;
                let ty=resolver.resolve_type(oid,-1,Oid::INVALID)?; let Some(member)=ty.enum_members().and_then(|e|e.oid(label)) else {
                    let name = resolver.format_type(oid, None)?;
                    return Err(Diagnostic::error(SqlState::INVALID_TEXT_REPRESENTATION,
                        format!(r#"invalid input value for enum {name}: "{label}""#)).into());
                };
                Ok(ScalarValue::named_enum(&ty,member).map_err(scalar::Error::from)?)

            }
            (CurrentWalLsn, []) => {
                let lsn = self.access.instance.engine().current_wal_lsn()?;
                Ok(ScalarValue::bigint(sql_types::postgres::Lsn(lsn).packed()))
            }
            (TablePrivilege | ColumnPrivilege | AnyColumnPrivilege | SequencePrivilege | FunctionPrivilege
                | TypePrivilege | SchemaPrivilege | DatabasePrivilege | ObjectAcl, args) =>
                self.privilege_function(function, args),
            (SequenceData | SequenceParameters | SequenceLastValue | SetValue | CurrentValue | LastValue, args) =>
                self.sequence_function(function, args),
            (CurrentXactId, []) => {
                let tx = self.access.owner.ok_or(scalar::Error::MissingInput)?;
                Ok(ScalarValue::bigint(tx.id() as i64))
            }
            (BackendPid, []) => Ok(ScalarValue::bigint(self.session.client_id as i32 as i64)),
            (IsBlocked, [pid, ids]) =>{let pid=pid.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;let ids=ids.as_bytes().ok().flatten().ok_or_else(||sql_error::invalid_row())?;

                let owners =
                    backend_ids(std::str::from_utf8(ids).map_err(|_| sql_error::invalid_row())?)?;
                let blocked = self
                    .access
                    .instance
                    .engine()
                    .client_is_blocked_by(pid as u32, &owners);
                Ok(ScalarValue::bigint(blocked.into()))

            }
            (CurrentSetting, [name, ..]) =>{let name=name.as_bytes().ok().flatten().ok_or_else(||sql_error::invalid_row())?;

                let Some(key) = Key::named(name) else {
                    if arguments.get(1).is_some_and(|v|v.as_i64()==Ok(Some(1))) {
                        return Ok(ScalarValue::NULL);
                    }
                    return Err(crate::diagnostic::unknown_variable());
                };
                let pending = self.pending.borrow();
                Ok(self.setting(key, pending.as_deref().unwrap_or(&self.session.settings)))

            }
            (SetConfig,[v,..]) if v.is_null()=> Err(Diagnostic::error(
                SqlState::NULL_VALUE_NOT_ALLOWED,
                "SET requires parameter name",
            )
            .into()),
            (SetConfig, [name, value, local]) =>{let name=name.as_bytes().ok().flatten().ok_or_else(||sql_error::invalid_row())?;

                let key = Session::session_key(name)?;
                let mut pending = self.pending.borrow_mut();
                let settings =
                    pending.get_or_insert_with(|| Box::new(self.session.settings.clone()));
                let change = match value.as_bytes().map_err(scalar::Error::from)? {
                    None=>None, Some(bytes)=>{
                        let text =
                            std::str::from_utf8(bytes).map_err(|_| sql_error::invalid_row())?;
                        Some(
                            settings
                                .parse(key, text)
                                .map_err(crate::diagnostic::configuration)?,
                        )
                    }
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
                    settings.assign(key, change, local.as_i64()==Ok(Some(1)), true);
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
        arguments: &[ScalarValue],
    ) -> Result<Box<dyn Iterator<Item = Vec<ScalarValue>>>, scalar::Error> {
        match (function, arguments) {
            (SessionFunction::Block { oid, returns_set: true, .. }, args) => {
                let rows = self.session.block_rows(self.access, oid, args).map_err(function_error)?;
                Ok(Box::new(rows.into_iter()))
            }
            // This installation has no extension control files or loader.
            (SessionFunction::AvailableExtensions, []) => Ok(Box::new(std::iter::empty())),
            (SessionFunction::OptionsToTable, [raw]) => {
                let raw = text_arg(raw).map_err(function_error)?;
                let options = sql_types::postgres::decode_text_array(raw).ok_or(scalar::Error::InvalidText)?;
                let rows = options.into_iter().map(|option| {
                    let (name, value) = option.split_once('=').unwrap_or((&option, ""));
                    vec![system_view::text(name), system_view::text(value)]
                });
                Ok(Box::new(rows))
            }
            (SessionFunction::SequenceParameters | SessionFunction::SequenceData, [id]) => {
                let row = self.sequence_record(function, id).map_err(function_error)?;
                Ok(Box::new(std::iter::once(row)))
            }
            (SessionFunction::PartitionTree, [id]) => {
                let id = oid_arg(id).map_err(function_error)?;
                let rows = self.access.resolver().and_then(|r| Ok(r.partition_tree(id)?))
                    .map_err(function_error)?;
                Ok(Box::new(rows.into_iter().map(|(id, parent, leaf, level)| vec![
                    ScalarValue::bigint(id.into()), parent.map_or(ScalarValue::NULL, |oid| ScalarValue::bigint(oid.into())),
                    ScalarValue::bigint(leaf.into()), ScalarValue::bigint(level),
                ])))
            }
            (SessionFunction::Unnest(ty), [raw]) =>{let raw=raw.as_bytes().ok().flatten().ok_or_else(||scalar::Error::TypeMismatch)?;

                use sql_types::postgres::{Array, Oid};
                let raw = std::str::from_utf8(raw).map_err(|_| scalar::Error::InvalidText)?;
                let array = Array::parse(raw, ty).ok_or(scalar::Error::InvalidText)?;
                let mut rows = Vec::with_capacity(array.elements.len());
                for element in array.elements {
                    let value = match element {
                        None => ScalarValue::NULL,
                        Some(v) if matches!(ty.array_element(), Some(Oid::INT2 | Oid::INT4 | Oid::OID)) =>
                            ScalarValue::bigint(v.parse().map_err(|_| scalar::Error::InvalidText)?),
                        Some(v) => system_view::text(v),
                    };
                    rows.push(vec![value]);
                }
                Ok(Box::new(rows.into_iter()))

            }
            (SessionFunction::GenerateSeries, [start, end]) =>{let start=start.as_i64().ok().flatten().ok_or_else(||scalar::Error::TypeMismatch)?;let end=end.as_i64().ok().flatten().ok_or_else(||scalar::Error::TypeMismatch)?;
Ok(Box::new((start..=end).map(|v| vec![ScalarValue::bigint(v)])))
            }
            (SessionFunction::PartitionAncestors, [id]) =>{let id=id.as_i64().ok().flatten().ok_or_else(||scalar::Error::TypeMismatch)?;

                let rows = self
                    .access
                    .resolver()
                    .and_then(|resolver| Ok(resolver.ancestors(catalog::Oid(id as u32))?))
                    .map_err(function_error)?;
                Ok(Box::new(rows.into_iter().map(|oid| vec![ScalarValue::bigint(oid.into())])))

            }
            _ => Err(scalar::Error::InvalidProgram),
        }
    }

    fn call(
        &self,
        function: SessionFunction,
        arguments: &[ScalarValue],
    ) -> Result<ScalarValue, scalar::Error> {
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
