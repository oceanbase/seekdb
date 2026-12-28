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

//! Build the executable aggregate subquery while retaining the syntax for
//! deparsing. See transformJsonArrayQueryConstructor in PostgreSQL.
use crate::node::{Kind, Name, Node, Select};
use sql_types::postgres::sql_json::SqlJson;

pub(crate) fn array_query(
    source: Node,
    format: Option<Node>,
    output: Option<(Node, Option<Node>)>,
    start: usize,
    end: usize,
) -> Result<Node, &'static str> {
    let name = |text: &str| Name {
        text: text.into(),
        quoted: false,
        start,
        end: start,
    };
    let mut value = Node::column(vec![name("q"), name("a")], false, start, end)?;
    let formatted = format.is_some();
    if let Some(fmt) = format {
        value = Node::callable(
            Kind::SqlJson(SqlJson::Format {
                utf8: !fmt.children.is_empty(),
            }),
            vec![value],
        )
        .expression(start, end)?;
        value.children.push(fmt);
    }
    let binary = output
        .as_ref()
        .is_some_and(|(ty, _)| ty.text.as_str() == "jsonb");
    let function = if binary {
        "jsonb_agg_strict"
    } else {
        "json_agg_strict"
    };
    let agg = Node::named_function(
        vec![name("pg_catalog"), name(function)],
        None,
        vec![value],
        None,
        start,
        end,
    )?;
    let mut inner = Node::callable(
        Kind::SqlJson(SqlJson::Aggregate {
            object: false,
            absent: true,
            unique: false,
        }),
        vec![agg],
    )
    .expression(start, end)?;
    if let Some((ty, fmt)) = output {
        inner.children.push(ty);
        inner.children.extend(fmt);
    }
    let mut table = Node::table(source, Some(name("q")))?;
    let column = Node::name(name("a")).with_kind(Kind::JsonArrayColumn);
    table
        .children
        .push(Node::new(Kind::DerivedColumns, vec![column]));
    let mut select = Box::<Select>::default();
    select.from.push(table);
    select.projection.push(Node::projection(inner, None));
    let query = Node::select(select)?.expression(start, end)?;
    Node::callable(
        Kind::SqlJson(SqlJson::ArrayQuery { formatted }),
        vec![query],
    )
    .expression(start, end)
}
