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

//! Pull up table-free SQL set functions as subqueries. The bare binder
//! deliberately declines relations that need locks or column privileges.
use crate::{LogicalOperator, LogicalPlan, Statistics};
use query::{BoundParameter, Expr, FunctionBody, TargetEntry};
use sql_types::postgres::routines::Volatility;
use std::borrow::Cow;

fn substitute(expr: &mut Expr, slots: &[usize], args: &[Expr]) -> Option<()> {
    if let Expr::Parameter(BoundParameter::Prepare { index, .. }) = expr {
        *expr = args.get(*slots.get(*index)?)?.clone();
    } else {
        let mut valid = Some(());
        expr.for_each_child_mut(|child| valid = valid.and_then(|_| substitute(child, slots, args)));
        valid?;
    }
    Some(())
}

/// A table-free body bound on the caller's snapshot. It owns all names
/// because the parser's buffer is released before operator substitution.
pub struct FunctionSource {
    target: TargetEntry<'static>,
    argument: Expr,
    fields: Vec<Vec<u8>>,
    alias: Vec<u8>,
    cast: bool,
    ordinality: bool,
    slots: Vec<usize>,
}

impl FunctionSource {
    pub fn capture(
        mut plan: LogicalPlan<'_>,
        slots: Vec<usize>,
        evaluator: &dyn crate::ExpressionEvaluator,
    ) -> Option<Self> {
        use LogicalOperator::*;
        plan.expand(evaluator).ok()?;
        let (root, discarded, ()) = plan.into_parts();
        if !discarded.is_empty() {
            return None;
        }
        let (columns, input) = match root {
            Window { columns, input, .. } | Project { columns, input, .. } => (columns, input),
            _ => return None,
        };
        let [target]: [_; 1] = columns.try_into().ok()?;
        let FunctionScan { argument, columns, alias, cast, ordinality, probes } = *input else {
            return None;
        };
        if !probes.is_empty() || argument.exceeds_volatility(Volatility::Stable)
            || target.expression.exceeds_volatility(Volatility::Stable)
        {
            return None;
        }
        Some(Self {
            target: TargetEntry {
                source_name: Cow::Owned(target.source_name.into_owned()),
                original_name: target.original_name.map(|s| Cow::Owned(s.into_owned())),
                display_name: Cow::Owned(target.display_name.into_owned()),
                ..target
            },
            argument,
            fields: columns,
            alias: alias.into_owned(),
            cast,
            ordinality,
            slots,
        })
    }
}

pub(super) fn expand<C: Statistics>(
    mut node: &mut LogicalOperator<'_>,
    catalog: &C,
) -> Option<()> {
    use LogicalOperator::*;
    while let Order { input, .. } | Distinct { input, .. } | Limit { input, .. }
        | Page { input, .. } | Project { input, .. } | Aggregate { input, .. }
        | Filter { input, .. } | Window { input, .. } = node
    {
        node = input;
    }
    let FunctionScan {
        argument: Expr::Call { sql: Some(def), operands, .. },
        columns,
        alias,
        ordinality: false,
        cast: false,
        probes,
    } = node else { return None };
    if !probes.is_empty() || !def.returns_set
        || def.language.is_procedural()
        || def.strict
        || def.volatility == Volatility::Volatile
        || !def.notices.is_empty()
        || columns.len() != 1
        || operands.len() != def.args.len()
        || !matches!(&def.body, FunctionBody::SqlQuery { updates, select: None, .. } if updates.is_empty())
        || !operands.iter().all(|expr| catalog.evaluator().constant_value(expr).is_some())
    {
        return None;
    }
    let mut body = catalog.function_source(def)?;
    if body.target.expression.sql_type().as_ref() != Some(&def.result) {
        return None;
    }
    substitute(&mut body.argument, &body.slots, operands)?;
    substitute(&mut body.target.expression, &body.slots, operands)?;
    let input = Box::new(FunctionScan {
        argument: body.argument,
        ordinality: body.ordinality,
        columns: body.fields,
        alias: Cow::Owned(body.alias),
        probes: Vec::new(),
        cast: body.cast,
    });
    let target = vec![body.target];
    let final_outputs = crate::logical_plan::final_outputs(&target, &[], false);
    let inner = if target[0].expression.contains_window() {
        Window { strategy:None,input, final_outputs, columns: target }
    } else {
        Project { join_scope: crate::JoinScope::Fixed, input, final_outputs, columns: target }
    };
    *node = Inline {
        input: Box::new(inner),
        name: alias.to_vec(),
        alias: std::mem::take(alias).into_owned(),
        column_aliases: std::mem::take(columns).into_iter().map(Cow::Owned).collect(),
        common_table: false,
        view: None,
        row_presence: false,
        lateral: false,
        schema: Vec::new(),
    };
    Some(())
}
