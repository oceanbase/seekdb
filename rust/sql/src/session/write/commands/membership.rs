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

//! Bind a materialized IN source and its consumer in separate scopes.
//! Preserve definition order for diagnostics and for the write executor.
use super::*;
use crate::select::{self, AnalyzedSelect, PlanOrigins, ReadInput};
use crate::session::explain::Origins;

pub(in crate::session::write) fn candidate(query: QuerySource<'_>) -> bool {
    let clause = query.node.with_clause();
    let mut defs = clause.definitions();
    if clause.is_recursive() || defs.len() != 1 {
        return false;
    }
    let Some(def) = defs.next() else { return false };
    // A data-modifying definition is always materialized, even when the
    // optional SELECT materialization flag is absent.
    if (!def.materialized && def.query.as_query().is_some()) || def.query.has_command_with() {
        return false;
    }
    let Some(body) = query.node.as_query() else {
        return false;
    };
    if body.sources().len() != 1 || body.projections().len() != 1 {
        return false;
    }
    let Some((_, sub, false)) = body
        .filter()
        .and_then(|f| f.as_node().membership_subquery())
    else {
        return false;
    };
    let Some(sub) = sub.as_query() else {
        return false;
    };
    matches!(sub.sources(),[entry] if entry.as_named_query_table().is_some_and(|t| t.name.as_text()==def.name.as_text()))
}

pub(super) fn singleton_insert(
    query: QuerySource<'_>,
    commands: &[Command],
    common: &[CommonRows],
) -> bool {
    let [
        Command {
            operation: Operation::Write { plan },
            ..
        },
    ] = commands
    else {
        return false;
    };
    let [cte] = common else {
        return false;
    };
    let Some(definition) = query.node.with_clause().definitions().next() else {
        return false;
    };
    !plan.merging
        && plan.target.views.is_empty()
        && matches!(plan.target.table, ModifyTarget::Table(_))
        && cte.columns.len() == 1
        && definition
            .query
            .default_insert()
            .and_then(|(_, expr)| expr)
            .and_then(|expr| expr.column_path())
            .is_some()
}

pub(super) fn bind(
    source: &Access<'_>,
    producer: Option<AnalyzedSelect<'_, &Access<'_>>>,
    scope: &Access<'_>,
    query: QuerySource<'_>,
    types: Parameters<'_>,
    observation: Option<&mut Observation>,
) -> error::Result<(Option<Command>, Command)> {
    let resolver = scope.resolver()?;
    let consumer = select::analyze_select(
        resolver,
        b"",
        query,
        select::SelectPurpose::Execute(types),
        || Ok(scope),
    )?;
    let mut first = producer
        .as_ref()
        .filter(|_| observation.is_some())
        .map(|input| Box::new(Origins::new(&input.query)));
    let mut second = observation
        .is_some()
        .then(|| Box::new(Origins::new(&consumer.query)));
    let producer = producer
        .map(|bound| {
            ReadInput::command(
                source.resolver()?,
                bound,
                first
                    .as_deref_mut()
                    .map(|observer| observer as &mut dyn PlanOrigins<_, _>),
            )
        })
        .transpose()?;
    let consumer = ReadInput::command(
        resolver,
        consumer,
        second
            .as_deref_mut()
            .map(|observer| observer as &mut dyn PlanOrigins<_, _>),
    )?;
    let (read, plan) = consumer.membership(producer)?;
    if let Some(observer) = observation {
        if let Some(first) = first {
            observer.read(first);
        }
        observer.read(second.ok_or_else(sql_error::invalid_row)?);
    }
    let source = read.map(|read| Command {
        inputs: Vec::new(),
        operation: Operation::Read(Box::new(read)),
        bindings: source.bindings.take(),
    });
    let main = Command {
        inputs: vec![0],
        operation: Operation::Read(Box::new(plan)),
        bindings: scope.bindings.take(),
    };
    Ok((source, main))
}
