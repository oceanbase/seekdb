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
mod json_plan;
mod physical;
mod measured;
pub(crate) use measured::{ViewInput, WriteSourcePlan};
pub(super) use measured::{definitions, plan_input, read, Analysis, Summary};
pub(super) mod mutation;
pub(super) use json_plan::{rows as json_rows, json_columns};

use super::{Access, Oid, Parameters, QueryRows};
use crate::system_view;
pub(crate) use physical::ViewFilters;
pub(super) use physical::{Origins, Plan};

pub(super) fn options(format: parser::query::ExplainFormat) -> error::Result<parser::query::PgExplainOptions> {
    use parser::query::ExplainFormat;
    match format {
        ExplainFormat::Postgres(options) => Ok(options),
        ExplainFormat::Access | ExplainFormat::Extended => Err(sql_error::unsupported()),
    }
}

pub(super) fn plan_columns(options: parser::query::PgExplainOptions) -> Vec<crate::SelectColumn> {
    if options.json { json_columns() } else { columns() }
}

pub(super) fn columns() -> Vec<crate::SelectColumn> {
    vec![system_view::column(b"QUERY PLAN", Oid::TEXT)]
}

pub(super) fn describe(
    access: &Access<'_>,
    query: crate::QuerySource<'_>,
    types: Parameters<'_>,
    options: parser::query::PgExplainOptions,
) -> error::Result<QueryRows> {
    if query.node.as_query().is_none() {
        return mutation::describe(access, query.analyzed_write(options), types, options, None);
    }
    let (plan, summary) = Summary::planning(options.summary, || {
        measured::read(access, query, types, options.verbose, None, None)
    })?;
    plan.rows(options.json, None, summary.as_ref())
}

pub(in crate::session) struct StatementPlan {
    plan: Plan,
    summary: Option<Summary>,
}

pub(in crate::session) enum WritePlans {
    Single(Plan),
    Rewritten(Vec<StatementPlan>),
}

impl WritePlans {
    pub(in crate::session) fn rows(
        self,
        json: bool,
        summary: Option<&Summary>,
    ) -> error::Result<QueryRows> {
        // Rules produce an ordered list of independent statements. No individual
        // statement owns the combined execution time of the entire rewrite.
        let plans = match self {
            Self::Single(plan) => {
                if json && summary.is_none() && plan.inline_input() {
                    return json_plan::inline(plan.json());
                }
                return plan.rows(json, None, summary);
            }
            Self::Rewritten(mut plans) if plans.len() == 1 && summary.is_some() => {
                return plans.remove(0).plan.rows(json, None, summary);
            }
            Self::Rewritten(plans) => plans,
        };
        if json {
            return json_plan::documents(&plans);
        }
        let mut lines = Vec::new();
        if plans.is_empty() {
            lines.push(vec![system_view::text("Query rewrites to nothing")]);
        }
        for statement in plans {
            if !lines.is_empty() {
                lines.push(vec![system_view::text("")]);
            }
            lines.extend(statement.plan.rows(false, None, statement.summary.as_ref())?.1);
        }
        Ok((columns(), lines))
    }
}
