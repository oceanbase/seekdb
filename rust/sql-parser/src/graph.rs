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

//! Property-graph syntax views. Node layout stays private to the parser; engine
//! binding reads named roles and never constructs graph syntax by child index.

use crate::node::{Kind, Node};

pub fn graph_table_graph(table: &Node) -> &Node { &table.children[0] }
pub fn graph_table_mode(table: &Node) -> u8 { table.children[1].value as u8 }
pub fn graph_table_pattern_node(table: &Node) -> &Node { &table.children[2] }
pub fn graph_table_projects_node(table: &Node) -> &Node { &table.children[4] }
pub fn graph_table_pattern(table: &Node) -> &[Node] { &table.children[2].children }
pub fn graph_table_shape(table: &Node) -> &Node { &table.children[3] }
pub fn graph_table_projections(table: &Node) -> &[Node] { &table.children[4].children }
pub fn graph_table_any_shortest(table: &Node) -> bool {
    table.children[5].kind == Kind::GraphAnyShortest
}
pub fn graph_pattern_variable(pattern: &Node) -> &Node { &pattern.children[0] }
pub fn graph_pattern_label(pattern: &Node) -> &Node { &pattern.children[1] }
pub fn graph_pattern_filter(pattern: &Node) -> &Node { &pattern.children[2] }
pub fn graph_pattern_direction(pattern: &Node) -> u8 { pattern.value as u8 }
pub fn graph_pattern_quantifier(pattern: &Node) -> &Node {
    // Vertex patterns carry an explicit Missing child, just like edge patterns.
    &pattern.children[3]
}
pub fn graph_quantifier_kind(quantifier: &Node) -> u8 { quantifier.value as u8 }
pub fn graph_quantifier_lower(quantifier: &Node) -> &Node { &quantifier.children[0] }
pub fn graph_quantifier_upper(quantifier: &Node) -> &Node { &quantifier.children[1] }
pub fn graph_shape_kind(shape: &Node) -> u8 { shape.value as u8 }
pub fn graph_shape_iterators(shape: &Node) -> &[Node] { &shape.children }

pub fn graph_ddl_name(statement: &Node) -> &Node { &statement.children[0] }
pub fn graph_ddl_vertices(statement: &Node) -> &[Node] { &statement.children[1].children }
pub fn graph_ddl_edges(statement: &Node) -> &[Node] { &statement.children[2].children }
pub fn graph_ddl_if_exists(statement: &Node) -> bool {
    statement.children[1].kind == Kind::IfExists
}
pub fn graph_element_table(element: &Node) -> &Node { &element.children[0] }
pub fn graph_element_keys(element: &Node) -> &[Node] { &element.children[1].children }
pub fn graph_element_label(element: &Node) -> &Node {
    &element.children[if element.kind == Kind::GraphVertex { 2 } else { 8 }]
}
pub fn graph_element_properties(element: &Node) -> &[Node] {
    &element.children[if element.kind == Kind::GraphVertex { 3 } else { 9 }].children
}
pub fn graph_endpoint_keys(element: &Node, destination: bool) -> &[Node] {
    &element.children[if destination { 5 } else { 2 }].children
}
pub fn graph_endpoint_table(element: &Node, destination: bool) -> &Node {
    &element.children[if destination { 6 } else { 3 }]
}
pub fn graph_endpoint_references(element: &Node, destination: bool) -> &[Node] {
    &element.children[if destination { 7 } else { 4 }].children
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse, ParseMode, Parsed, SqlMode, StackBounds};

    fn sql(text: &str) -> Parsed {
        parse(text.as_bytes(), SqlMode::default(), ParseMode::Sql,
            StackBounds { low: 0, high: usize::MAX })
            .unwrap_or_else(|error| panic!("{text}: {}", error.message))
    }

    #[test]
    fn bounded_path_preserves_roles_and_scalar_expression_syntax() {
        let parsed = sql("SELECT * FROM GRAPH_TABLE(g MATCH ANY SHORTEST TRAIL \
            (a IS person WHERE a.id=?) -[e IS knows WHERE e.kind='a->b']->{0,6} \
            (b IS person WHERE b.age>=18) ONE ROW PER STEP (v1,se,v2) \
            COLUMNS(VERTEX_ID(v1) AS src, MATCHNUM() AS m, ELEMENT_NUMBER(se) AS n)) q");
        let table = &crate::query::query_sources(parsed.root())[0];
        let graph = crate::query::table_source(table);
        assert!(graph.kind == Kind::GraphTable);
        assert!(graph_table_any_shortest(graph));
        assert_eq!(graph_table_mode(graph), 1);
        let patterns = graph_table_pattern(graph);
        assert_eq!(patterns.len(), 3);
        assert_eq!(graph_pattern_variable(&patterns[0]).as_text(), b"a");
        assert_eq!(graph_pattern_label(&patterns[1]).as_text(), b"knows");
        assert!(graph_pattern_filter(&patterns[1]).kind == Kind::Binary);
        let quantifier = graph_pattern_quantifier(&patterns[1]);
        assert_eq!(graph_quantifier_kind(quantifier), 1);
        assert_eq!(graph_quantifier_lower(quantifier).value, 0);
        assert_eq!(graph_quantifier_upper(quantifier).value, 6);
        let shape = graph_table_shape(graph);
        assert_eq!(graph_shape_kind(shape), 1);
        assert_eq!(graph_shape_iterators(shape).len(), 3);
        assert_eq!(graph_table_projections(graph).len(), 3);
        assert_eq!(parsed.parameters(), 1);
    }

    #[test]
    fn property_graph_mapping_keeps_composite_key_order() {
        let parsed = sql("CREATE PROPERTY GRAPH g VERTEX TABLES \
            (people KEY (tenant,id) LABEL person PROPERTIES (id,name)) EDGE TABLES \
            (links KEY (tenant,eid) SOURCE KEY (tenant,src) REFERENCES people (tenant,id) \
            DESTINATION KEY (tenant,dst) REFERENCES people (tenant,id) LABEL knows PROPERTIES (eid))");
        assert!(parsed.root().kind == Kind::CreatePropertyGraph);
        let vertex = &graph_ddl_vertices(parsed.root())[0];
        assert_eq!(graph_element_keys(vertex)[0].as_text(), b"tenant");
        assert_eq!(graph_element_keys(vertex)[1].as_text(), b"id");
        let edge = &graph_ddl_edges(parsed.root())[0];
        assert_eq!(graph_endpoint_keys(edge, false)[1].as_text(), b"src");
        assert_eq!(graph_endpoint_keys(edge, true)[1].as_text(), b"dst");
        assert_eq!(graph_endpoint_references(edge, true)[1].as_text(), b"id");
        let dropped = sql("DROP PROPERTY GRAPH IF EXISTS g");
        assert!(graph_ddl_if_exists(dropped.root()));
        assert!(sql("SHOW CREATE PROPERTY GRAPH g").root().kind == Kind::ShowCreatePropertyGraph);
    }

    #[test]
    fn semantic_rejections_remain_parseable_and_invalid_bounds_do_not() {
        for (segment, kind, direction) in [
            ("-[e IS knows]->{2}", 0, 0),
            ("<-[e IS knows]-{,3}", 1, 1),
            ("-[e IS knows]-{1,3}", 1, 2),
            ("-[e IS knows]->{1,}", 1, 0),
            ("-[e IS knows]->*", 2, 0),
            ("-[e IS knows]->+", 3, 0),
        ] {
            let parsed = sql(&format!("SELECT * FROM GRAPH_TABLE(g MATCH SIMPLE \
                (a IS person){segment}(b IS person) COLUMNS(b.id AS id)) q"));
            let graph = crate::query::table_source(&crate::query::query_sources(parsed.root())[0]);
            let edge = &graph_table_pattern(graph)[1];
            assert_eq!(graph_pattern_direction(edge), direction);
            assert_eq!(graph_quantifier_kind(graph_pattern_quantifier(edge)), kind);
        }
        for bound in ["{,}", "{-1,3}", "{1,?}", "{1.5,3}"] {
            let query = format!("SELECT * FROM GRAPH_TABLE(g MATCH (a IS person) \
                -[e IS knows]->{bound}(b IS person) COLUMNS(b.id AS id)) q");
            assert!(parse(query.as_bytes(), SqlMode::default(), ParseMode::Sql,
                StackBounds { low: 0, high: usize::MAX }).is_err(), "{bound}");
        }
    }
}
