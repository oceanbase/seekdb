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

//! Parse and bind a function body on the current statement snapshot.

use super::Binder;
use binding::state::Parameters;
use query::RangeTableEntry as Entry;

pub(super) fn expand<'a>(
    resolver: catalog::Resolver<'_, '_>,
    settings: crate::CompileSettings,
    entry: &Entry<'a>,
) -> Option<Entry<'a>> {
    let candidate = optimizer::logical_optimizer::blocks::Inline::candidate(entry)?;
    let def = candidate.function;
    let (source, names, _) = resolver.inline_sql_function(def.oid).ok()??;
    let mut parsed = crate::session::parse(source.as_bytes(), settings).ok()?;
    let count = parsed.parameter_count().ok()? as usize;
    let slots = if count == 0 {
        let locals = names
            .iter()
            .map(|name| parser::LocalName::Value(name))
            .collect::<Vec<_>>();
        parsed.bind_locals(&locals).ok()?
    } else if count <= def.args.len() {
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
    let tree = binding::bind_native_read(
        query.node,
        query.source,
        settings.binding(b"", false),
        &binder,
    )
    .ok()??;
    candidate.expand(tree, &slots)
}
