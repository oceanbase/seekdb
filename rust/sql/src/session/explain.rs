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

//! Describe the selected statement before formatting it for the client.
mod buffers;
pub(super) use buffers::BufferReads;
mod json_plan;
mod yaml;
use parser::query::{PgExplainOptions, PgExplainOutput};
mod settings;
pub(super) use settings::{collect as planning_settings, settings as settings_snapshot};
type PlannerSettings = Vec<(&'static str, String)>;
mod physical;
mod measured;
mod serialization;
pub(crate) use measured::{ViewInput, WriteSourcePlan};
pub(super) use measured::{definitions, plan_input, read, Analysis, Summary};
pub(super) mod mutation;
pub(super) use json_plan::{encode, json_columns};

use super::{Access, Oid, Parameters, QueryRows};
use crate::system_view;
pub(crate) use physical::ViewFilters;
pub(super) use physical::{Origins, Plan};

pub(super) fn metrics(options: parser::query::PgExplainOptions) -> executor::PlanMetrics {
    let workers = options.verbose && options.output == PgExplainOutput::Json;
    executor::PlanMetrics::with_timing(options.timing)
        .with_workers(workers)
        .with_io(options.io || engine::io_timing_enabled() || (workers && options.buffers))
}

pub(super) fn options(format: parser::query::ExplainFormat) -> error::Result<parser::query::PgExplainOptions> {
    use parser::query::ExplainFormat;
    match format {
        ExplainFormat::Postgres(options) => Ok(options),
        ExplainFormat::Access => Err(sql_error::unsupported()),
    }
}

pub(super) fn plan_columns(options: parser::query::PgExplainOptions) -> Vec<crate::SelectColumn> {
    if options.output == PgExplainOutput::Json { json_columns() } else { columns() }
}

pub(super) fn columns() -> Vec<crate::SelectColumn> {
    vec![system_view::column(b"QUERY PLAN", Oid::TEXT)]
}

// Capture the explained query before rewriting, substituting EXECUTE arguments,
// or running nested commands that can change the session's settings.
#[derive(Clone, Copy)]
pub(super) struct PlanOutput {
    pub(super) options: PgExplainOptions,
    query_id: Option<i64>,
}

impl PlanOutput {
    pub(super) fn identified(options: PgExplainOptions, query_id: Option<i64>) -> Self {
        Self { options, query_id: query_id.filter(|_| options.verbose) }
    }

    pub(super) fn new(access: &Access<'_>, node: &parser::Node, options: PgExplainOptions) -> Self {
        Self::for_session(access.settings.map(|(_, session)| session), node, options)
    }

    pub(super) fn for_session(
        session: Option<&variables::SessionSettings>,
        node: &parser::Node,
        options: PgExplainOptions,
    ) -> Self {
        let query_id = (options.verbose && session.is_some_and(|s| s.compute_query_id()))
            .then(|| node.query_id());
        Self { options, query_id }
    }
}

pub(super) fn describe(
    access: &Access<'_>,
    query: crate::QuerySource<'_>,
    (types, values): (Parameters<'_>, &[values::ScalarValue]),
    output: PlanOutput,
) -> error::Result<QueryRows> {
    let options = output.options;
    // Infer placeholder types as for PREPARE, without supplying values to
    // partition pruning or substituting them in the displayed plan.
    let types = match types {
        Parameters::Simple if options.generic_plan => Parameters::Prepared(&[]),
        _ => types,
    };
    if query.node.as_query().is_none() {
        return mutation::describe(access, query.analyzed_write(options), types, output, None);
    }
    let (plan, summary) = Summary::planning(options, || {
        // A PL/pgSQL USING list is an external source of values. Only
        // unbound placeholders belong to GENERIC_PLAN itself.
        let display = if options.generic_plan { values } else { &[] };
        measured::read(access, query, types, display, options, None, None)
    })?;
    plan.rows(access, output, None, summary.as_ref())
}
