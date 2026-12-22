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

use super::{Calls, Diagnostic, ScalarValue, SqlState};
use sql_types::postgres::{acl::Privileges, Oid, TupleId};

fn unsupported(message: impl Into<String>) -> error::Error {
    Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED, message).into()
}

// Only a projected system column identifies a heap. Do not accept a
// computed expression or an ordinary column just because it is named ctid.
fn heap_source<'a>(
    query: &'a query::Query<'static>,
    slot: usize,
) -> error::Result<&'a query::RelationRef<'static>> {
    use query::{ColumnRef, Expr, RangeTableEntry};
    let target = query
        .projection
        .get(slot)
        .ok_or_else(sql_error::invalid_row)?;
    if let Expr::Column(ColumnRef::Column(var)) = &target.expression {
        if var.catalog_id() == Some(query::CatalogColumnId(catalog::CTID_COLUMN)) {
            if let Some(RangeTableEntry::Table(source)) =
                query.relations.get(var.relation.0 as usize)
            {
                return Ok(source);
            }
        }
    }
    // currtid_for_view distinguishes a TID expression with no source tuple
    // from a missing column or a column of the wrong type.
    Err(Diagnostic::error(SqlState::INTERNAL_ERROR, "currtid cannot handle this view").into())
}

impl Calls<'_> {
    pub(super) fn current_tid(
        &self,
        name: &str,
        value: &ScalarValue,
    ) -> error::Result<ScalarValue> {
        let packed = value
            .as_i64()
            .map_err(scalar::Error::from)?
            .ok_or_else(sql_error::invalid_row)?;
        let tid = TupleId::unpack(packed).ok_or_else(sql_error::invalid_row)?;
        let (schema, table) = parser::postgres_object_name(name).ok_or_else(sql_error::syntax)?;
        let resolver = self.access.resolver()?;
        let relation = resolver
            .relation(catalog::TableName {
                schema: schema.as_deref().unwrap_or_default(),
                table: &table,
            })?
            .ok_or_else(|| {
                Diagnostic::error(
                    SqlState::UNDEFINED_TABLE,
                    format!(r#"relation "{name}" does not exist"#),
                )
            })?;
        if relation.is_index() || relation.is_partitioned_index() {
            let mut error = Diagnostic::error(
                SqlState::WRONG_OBJECT_TYPE,
                format!(r#"cannot open relation "{table}""#),
            );
            error.detail = Some("This operation is not supported for indexes.".into());
            return Err(error.into());
        }
        let actor = Oid(self.session.execution_settings().current_role());
        relation.authorize(actor, None, Privileges::SELECT)?;
        if relation.is_view() {
            let columns = relation.view_columns()?;
            let index = columns
                .iter()
                .position(|(name, _)| name == catalog::CTID_NAME)
                .ok_or_else(|| unsupported("currtid cannot handle views with no CTID"))?;
            if columns[index].1.oid() != Oid::TID {
                return Err(unsupported("ctid isn't of type TID"));
            }
            let query = relation.view_query()?;
            let source = heap_source(&query, index)?;
            let base = resolver.stored_relation(source)?;
            base.authorize(actor, None, Privileges::SELECT)?;
            self.heap_current_tid(&base, tid)
        } else {
            self.heap_current_tid(&relation, tid)
        }
    }

    fn heap_current_tid(
        &self,
        relation: &catalog::ResolvedRelation<'_, '_>,
        tid: TupleId,
    ) -> error::Result<ScalarValue> {
        let name = relation.name();
        let invalid = || {
            Diagnostic::error(
                SqlState::INVALID_PARAMETER_VALUE,
                format!(
                    r#"tid ({}, {}) is not valid for relation "{}""#,
                    tid.block(),
                    tid.offset(),
                    name.table
                ),
            )
        };
        let no_heap = || {
            unsupported(format!(
                r#"cannot look at latest visible tid for relation "{}.{}""#,
                name.schema, name.table
            ))
        };
        if relation.is_partitioned_table() || relation.is_foreign_table() {
            return Err(no_heap());
        }
        if relation.is_sequence() {
            // A sequence owns a single physical page independent of its counter.
            if tid.block() != 0 || tid.offset() == 0 {
                return Err(invalid().into());
            }
            return Ok(ScalarValue::bigint(tid.packed()));
        }
        let table = relation.table()?;
        if table.has_clustered_primary() {
            return Err(no_heap());
        }
        let engine = self.access.instance.engine();
        let snapshot = self.access.snapshot.latest_committed_view()?;
        // Permanent hidden keys survive UPDATE. An instance-wide lease does
        // not tell us whether this particular Tablet ever contained a slot.
        let locator = tid.heap_locator().ok_or_else(invalid)?;
        let key = row_store::key(locator as i64);
        if !relation.is_temporary() {
            let read = engine.read(table.tablet, &snapshot, None)?;
            if read.get_many(&[&key])?[0].is_none() { return Err(invalid().into()); }
            return Ok(ScalarValue::bigint(tid.packed()));
        }
        let count = match self.access.owner {
            Some(tx) => engine.allocated_row_ids(tx, table.tablet)?,
            None => snapshot.allocated_heap_rows(table.tablet)?,
        };
        // Like a heap scan, validate the block, not the existence of the
        // particular slot. A deleted tuple need not have a successor.
        if locator - u64::from(tid.offset()) >= count {
            return Err(invalid().into());
        }
        let latest = snapshot.latest_heap_key(table.tablet, key)?;
        if latest != key
            && engine
                .read(table.tablet, &snapshot, None)?
                .get_many(&[&latest])?[0]
                .is_none()
        {
            return Ok(ScalarValue::bigint(tid.packed()));
        }
        let id = u64::from_be_bytes(latest) ^ (1 << 63);
        let output = TupleId::from_heap_locator(id).ok_or_else(sql_error::invalid_row)?;
        Ok(ScalarValue::bigint(output.packed()))
    }
}
