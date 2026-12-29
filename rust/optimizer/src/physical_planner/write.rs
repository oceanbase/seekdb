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

//! Select direct mutation access without changing qualification or lock
//! order. A parameter in a full primary key remains a parameter at runtime.
use crate::path::{Cost, Inputs, Path, Paths, Properties, Request, ResultId};
use crate::{
    LogicalOperator, LogicalPlan, Unsupported,
    access::{point_arguments, primary_access, search_keys},
    logical_plan::Modification,
};
use values::PrimaryKeySelection;

#[derive(Clone, Copy)]
pub struct PrimaryKeyLookup {
    pub column: u64,
    pub value: i64,
}

impl PrimaryKeyLookup {
    fn equality(write: &Modification) -> Option<Self> {
        let Modification::Delete(query::DeleteRows { filter }) = write else {
            return None;
        };
        // The executor rechecks all qualifications, including view
        // security conditions. Only propagate an equality to the probe.
        filter.iter().find_map(|predicate| {
            let query::Predicate::Compare {
                left: query::Expr::Column(query::ColumnRef::Column(var)),
                right: query::Expr::SignedInteger { value, .. },
                operator,
                ..
            } = predicate
            else {
                return None;
            };
            if crate::access::key_comparison(*operator) != Some(query::Comparison::Eq)
                || !var.column_type.sql_type.is_signed_integer()
            {
                return None;
            }
            Some(Self {
                column: var.catalog_id()?.0,
                value: *value,
            })
        })
    }
}

pub struct WriteStrategy {
    pub selection: PrimaryKeySelection,
    pub point: Option<Vec<values::KeyArgument>>,
    pub delete_key: Option<PrimaryKeyLookup>,
}

pub fn select<'a>(
    mut plan: LogicalPlan<'static>,
    keys: impl Iterator<Item = (usize, u64, &'a sql_types::SqlType)>,
    evaluator: &dyn crate::ExpressionEvaluator,
) -> Result<LogicalPlan<'static>, Unsupported> {
    let LogicalOperator::Modify { command, strategy } = &mut plan.root else {
        return Err(Unsupported);
    };
    let filter = match command.as_ref() {
        Modification::Insert(_) => None,
        Modification::Update{rows,..} => Some(rows.filter.as_slice()),
        Modification::Delete(delete) => Some(delete.filter.as_slice()),
    };
    let mut selection = PrimaryKeySelection::Full;
    let mut point = None;
    if let Some(filter) = filter {
        if !filter.is_empty() {
            let mut parts: Vec<_> = keys.collect();
            let primary = match parts.as_slice() {
                [(_, id, ty)] if ty.base_type().is_signed_integer() => Some(*id),
                _ => None,
            };
            selection = primary_access(&search_keys(filter), primary);
            if matches!(selection, PrimaryKeySelection::Full) {
                parts.sort_unstable_by_key(|part| part.0);
                let keys = parts.into_iter().map(|(_, id, ty)| (id, ty));
                point = point_arguments(filter, keys, evaluator);
            }
        }
    }
    let result = ResultId(0);
    let mut paths = Paths::new(2);
    let mut add = |selection, point| {
        paths.add(Path {
            result,
            inputs: Inputs::None,
            properties: Properties::default(),
            cost: Cost::Rule,
            strategy: Some(Box::new(WriteStrategy {
                selection,
                point,
                delete_key: PrimaryKeyLookup::equality(command),
            })),
        })
    };
    let key = (!matches!(selection, PrimaryKeySelection::Full) || point.is_some())
        .then(|| add(selection, point));
    let full = add(PrimaryKeySelection::Full, None);
    let winner = paths
        .choose(&Request::serial(result), key.into_iter().chain([full]))
        .ok_or(Unsupported)?;
    *strategy = paths.take_strategy(winner);
    Ok(plan)
}
