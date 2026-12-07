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

use sql_parser::{GeometryType, Node, ParseFailure, ParseMode, SqlMode, StackBounds};

pub(crate) struct RoutineDisplay {
    pub parameters: Vec<u8>,
    pub body: Vec<u8>,
    pub geometry: u32,
}

pub(crate) fn read(
    sql: &[u8],
    mode: SqlMode,
    bounds: StackBounds,
) -> Result<RoutineDisplay, ParseFailure> {
    let parsed = sql_parser::parse(sql, mode, ParseMode::RoutineDefinition, bounds)?;
    let routine = parsed
        .root()
        .create_routine()
        .expect("routine definition entry validates the root");
    let source = if parsed.expanded_sql().is_empty() {
        sql
    } else {
        parsed.expanded_sql()
    };
    let text = |node: &Node| {
        let span = node.span();
        source[span.start..span.end].to_vec()
    };
    let geometry =
        routine.returns.map_or(31, |returns| {
            match sql_parser::expression::type_syntax(returns).geometry {
                GeometryType::Geometry => 0,
                GeometryType::Point => 1,
                GeometryType::LineString => 2,
                GeometryType::Polygon => 3,
                GeometryType::MultiPoint => 4,
                GeometryType::MultiLineString => 5,
                GeometryType::MultiPolygon => 6,
                GeometryType::GeometryCollection => 7,
            }
        });
    Ok(RoutineDisplay {
        parameters: routine.parameters.map(text).unwrap_or_default(),
        body: text(routine.body),
        geometry,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_declarations_preserve_parameter_and_body_spelling() {
        let read_sql = |sql: &[u8]| {
            read(
                sql,
                SqlMode::default(),
                StackBounds {
                    low: 0,
                    high: usize::MAX,
                },
            )
            .unwrap()
        };
        let text = read_sql(b"function f( p int ) returns point return NULL");
        assert_eq!(text.geometry, 1);
        assert_eq!(text.parameters, b" p int ");
        assert_eq!(text.body, b"return NULL");
        let text = read_sql(b"procedure p() begin select 1; end");
        assert!(text.parameters.is_empty());
        assert_eq!(text.body, b"begin select 1; end");
    }
}
