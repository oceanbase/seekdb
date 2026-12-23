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
use super::{Binder, Expr};
use binding::state::Parameters;
use query::{BoundParameter, FunctionBody, Query, RangeTableEntry as Entry};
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

pub(super) fn expand<'a>(
    resolver: catalog::Resolver<'_, '_>,
    settings: crate::CompileSettings,
    entry: &Entry<'a>,
) -> Option<Entry<'a>> {
    let Entry::Generator {
        argument:
            Expr::Call {
                sql: Some(def),
                operands,
                ..
            },
        columns,
        alias,
        ordinality: false,
        function_source: true,
        cast: false,
        ..
    } = entry
    else {
        return None;
    };
    if !def.returns_set
        || def.language.is_procedural()
        || def.strict
        || def.volatility == Volatility::Volatile
        || !def.notices.is_empty()
        || columns.len() != 1
        || operands.len() != def.args.len()
        || !matches!(&def.body,FunctionBody::SqlQuery { updates,select:None,.. } if updates.is_empty())
        || !operands
            .iter()
            .all(|expr| super::constant_value(expr).is_some())
    {
        return None;
    }
    let (source, names, _) = resolver.inline_sql_function(def.oid).ok()??;
    let mut parsed = crate::session::parse(source.as_bytes(), settings).ok()?;
    let count = parsed.parameter_count().ok()? as usize;
    let slots = if count == 0 {
        let locals = names
            .iter()
            .map(|name| parser::LocalName::Value(name))
            .collect::<Vec<_>>();
        parsed.bind_locals(&locals).ok()?
    } else if count <= operands.len() {
        (0..count).collect()
    } else {
        return None;
    };
    let crate::Statement::Select {
        query,
        explain: None,
    } = parsed.classify().ok()?
    else {
        return None;
    };
    let params = slots
        .iter()
        .map(|&slot| def.args.get(slot).cloned())
        .collect::<Vec<_>>();
    let binder = Binder::new(resolver, Parameters::Prepared(&params));
    let mut tree = binding::bind_native_read(
        query.node,
        query.source,
        settings.binding(b"", false),
        &binder,
    )
    .ok()??;
    if tree.projection.len() != 1
        || tree.relations.len() != 1
        || tree.set.is_some()
        || !tree.subqueries.is_empty()
        || !tree.common_tables.is_empty()
        || tree.limit.is_some()
        || tree.lock.is_some()
        || tree.output_target.is_some()
        || tree.grouping.is_some()
        || !tree.having.is_empty()
        || !tree.order.is_empty()
        || !tree.filter.is_empty()
        || !tree.warnings.is_empty()
        || !tree.hints.items.is_empty()
    {
        return None;
    }
    let mut target = tree.projection.pop()?;
    if target.expression.sql_type().as_ref() != Some(&def.result)
        || target.expression.exceeds_volatility(Volatility::Stable)
    {
        return None;
    }
    let Entry::Generator {
        mut argument,
        columns: fields,
        cast,
        ordinality,
        alias: inner,
        generated_id,
        function_source: true,
        ..
    } = tree.relations.pop()?
    else {
        return None;
    };
    if argument.exceeds_volatility(Volatility::Stable) {
        return None;
    }
    substitute(&mut argument, &slots, operands)?;
    substitute(&mut target.expression, &slots, operands)?;
    // Detach names from the transient function source before dropping it.
    let target = query::TargetEntry {
        source_name: Cow::Owned(target.source_name.into_owned()),
        original_name: target.original_name.map(|s| Cow::Owned(s.into_owned())),
        display_name: Cow::Owned(target.display_name.into_owned()),
        ..target
    };
    let generator = Entry::Generator {
        argument,
        columns: fields,
        cast,
        ordinality,
        alias: Cow::Owned(inner.into_owned()),
        name: b"",
        generated_id,
        function_source: true,
    };
    let tree = Query {
        projection: vec![target],
        relations: vec![generator],
        hints: Default::default(),
        output_target: None,
        subqueries: vec![],
        common_tables: vec![],
        set: None,
        ..tree
    };
    Some(Entry::Derived {
        joined: false,
        query: Box::new(tree),
        alias: alias.clone(),
        anonymous_id: None,
        column_aliases: columns.iter().cloned().map(Cow::Owned).collect(),
        snapshot: None,
        hybrid_search: false,
        lateral: false,
    })
}
