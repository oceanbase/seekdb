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
use crate::SelectColumn;
use parser::query::CommonTable;
use executor::expression::traversal::{Cycle, Traversal, TraversalKey};
use sql_types::{ColumnDesc, Oid, SqlType};

fn generated(node: &parser::Node, ty: SqlType) -> SelectColumn {
    SelectColumn {
        procedure_labels: None,
        descriptor: ColumnDesc::new(ty, true),
        display_length: None,
        computed: true,
        primary_key: false,
        schema: Vec::new(),
        table: Vec::new(),
        original_table: Vec::new(),
        name: node.as_text().to_vec(),
        original_name: Vec::new(),
    }
}

pub(super) fn prepare(
    table: &CommonTable<'_>, columns: &mut Vec<SelectColumn>,
    mut evaluate: impl FnMut(&parser::Node) -> error::Result<QueryRows>,
) -> error::Result<Traversal> {
    let mut result = Traversal::default();
    if table.search.is_none() && table.cycle.is_none() { return Ok(result); }
    let names = columns.iter().map(|c| c.name.as_slice()).collect::<Vec<_>>();
    let (search, cycle) = binding::traversal_columns(table, &names)?;
    let key = |slots: Vec<usize>, breadth| {
        let fields = slots.iter().map(|&i| (String::from_utf8_lossy(names[i]).into_owned(),
            columns[i].descriptor.sql_type.clone())).collect();
        TraversalKey::new(slots, fields, breadth).ok_or_else(sql_error::unsupported)
    };
    let mut generated_columns = Vec::new();
    if let Some(s) = table.search {
        let key = key(search, s.breadth)?;
        let ty = if s.breadth { key.layout.clone() } else { Oid::RECORD_ARRAY.sql_type() };
        generated_columns.push(generated(s.sequence, ty));
        result.search = Some((key, s.breadth));
    }
    if let Some(c) = table.cycle {
        let (ty, marked, unmarked) = if let Some(values) = c.values {
            let (types, rows) = evaluate(values)?;
            let [yes, no] = types.as_slice() else { return Err(sql_error::unsupported()) };
            let ty = yes.descriptor.sql_type.clone();
            let other = no.descriptor.sql_type.oid();
            if ty.oid() != other {
                let error = Diagnostic::error(SqlState::DATATYPE_MISMATCH, format!(
                    "CYCLE types {} and {} cannot be matched", ty.oid().display_name(), other.display_name()));
                if let Some(p) = values.as_query().and_then(|q| q.projections().nth(1)) {
                    return Err(error.at_offset(p.node().span().start).into());
                }
                return Err(error.into());
            }
            if matches!(other, Oid::POINT | Oid::JSON) {
                return Err(Diagnostic::error(SqlState::UNDEFINED_FUNCTION, format!(
                    "could not identify an equality operator for type {}", other.display_name())).into());
            }
            // During describe the expressions are bound without evaluating them.
            match rows.first().map(Vec::as_slice) {
                Some([yes, no]) => (ty, yes.clone(), no.clone()),
                None => (ty, ScalarValue::NULL, ScalarValue::NULL),
                _ => return Err(sql_error::unsupported()),
            }
        } else {
            (Oid::BOOL.sql_type(), ScalarValue::boolean(true), ScalarValue::boolean(false))
        };
        generated_columns.push(generated(c.mark, ty));
        generated_columns.push(generated(c.path, Oid::RECORD_ARRAY.sql_type()));
        result.cycle = Some(Cycle { key: key(cycle, false)?, marked, unmarked });
    }
    columns.extend(generated_columns);
    Ok(result)
}
