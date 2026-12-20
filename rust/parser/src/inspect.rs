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

use crate::ast::{self, ColumnReference, ExpressionInfo, ExpressionRootFunction, ParseMode};
use crate::node::{Kind, Node};
use crate::{ParseFailure, SqlMode, StackBounds};

pub fn inspect_expression(sql: &[u8], mode: SqlMode, bounds: StackBounds) -> Result<ExpressionInfo, ParseFailure> {
    let parsed = crate::parse(sql, mode, ParseMode::Expression, bounds)?;
    let mut root = parsed.root();
    while root.kind == Kind::Parenthesized {
        root = &root.children[0];
    }
    let function_name = match root.kind {
        Kind::Function | Kind::Cast | Kind::StringConcat => crate::expression::call_name(root).into(),
        _ => String::new(),
    };
    let mut columns = Vec::new();
    collect_columns(root, &mut columns);
    Ok(ExpressionInfo {
        root_kind: root.kind,
        cast_array: root.kind == Kind::Cast && crate::expression::cast_array(root),
        function_name,
        qualified_function: !crate::expression::call_qualifiers(root).is_empty(),
        columns,
    })
}

pub fn expression_root_function(info: &ExpressionInfo) -> ExpressionRootFunction {
    match info.root_kind {
        Kind::JsonQuery => ExpressionRootFunction::JsonQuery,
        Kind::Cast if info.cast_array => ExpressionRootFunction::JsonQuery,
        Kind::Function | Kind::StringConcat | Kind::Cast if !info.qualified_function => {
            ExpressionRootFunction::Builtin
        }
        _ => ExpressionRootFunction::Other,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GeneratedColumnRole {
    Ordinary,
    Multivalue,
    VectorId,
    VectorType,
    Vector,
    VectorScn,
    VectorKey,
    VectorData,
    VectorChunk,
    IvfCenterId,
    IvfCenterVector,
    IvfDataVector,
    IvfMetaId,
    IvfMetaVector,
    IvfPqCenterId,
    IvfPqCenterIds,
    SparseDimension,
    SparseValue,
    WordSegment,
    WordCount,
    DocumentLength,
    Spatial,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GeneratedColumnReferences {
    Valid,
    Qualified,
    WildcardOrMissing,
}

pub struct GeneratedColumnMetadata {
    pub role: GeneratedColumnRole,
    pub references: GeneratedColumnReferences,
}

/// Describes a stored generated column without resolving a SQL evaluator.
pub fn generated_column_metadata(info: &ExpressionInfo) -> GeneratedColumnMetadata {
    use GeneratedColumnReferences as References;
    use GeneratedColumnRole as Role;

    let references = info
        .columns
        .iter()
        .find_map(|column| {
            if column.parts.len() > 1 || (column.wildcard && !column.parts.is_empty()) {
                Some(References::Qualified)
            } else if column.wildcard || column.parts.is_empty() {
                Some(References::WildcardOrMissing)
            } else {
                None
            }
        })
        .unwrap_or(References::Valid);
    let role = match expression_root_function(info) {
        ExpressionRootFunction::JsonQuery => Role::Multivalue,
        ExpressionRootFunction::Builtin => match info.function_name.to_ascii_lowercase().as_str() {
            "vec_vid" => Role::VectorId,
            "vec_type" => Role::VectorType,
            "vec_vector" | "embedded_vec" => Role::Vector,
            "vec_scn" => Role::VectorScn,
            "vec_key" => Role::VectorKey,
            "vec_data" => Role::VectorData,
            "vec_chunk" => Role::VectorChunk,
            "vec_ivf_center_id" => Role::IvfCenterId,
            "vec_ivf_center_vector" | "vec_ivf_pq_center_vector" => Role::IvfCenterVector,
            "vec_ivf_flat_data_vector" | "vec_ivf_sq8_data_vector" => Role::IvfDataVector,
            "vec_ivf_meta_id" => Role::IvfMetaId,
            "vec_ivf_meta_vector" => Role::IvfMetaVector,
            "vec_ivf_pq_center_id" => Role::IvfPqCenterId,
            "vec_ivf_pq_center_ids" => Role::IvfPqCenterIds,
            "spiv_dim" => Role::SparseDimension,
            "spiv_value" => Role::SparseValue,
            "word_segment" => Role::WordSegment,
            "word_count" => Role::WordCount,
            "doc_length" => Role::DocumentLength,
            "spatial_cellid" | "spatial_mbr" => Role::Spatial,
            "json_query" => Role::Multivalue,
            _ => Role::Ordinary,
        },
        _ => Role::Ordinary,
    };
    GeneratedColumnMetadata { role, references }
}

#[cfg(test)]
mod generated_column_tests {
    use super::*;

    fn inspect(sql: &[u8]) -> (ExpressionInfo, GeneratedColumnMetadata) {
        let info = inspect_expression(sql, SqlMode::default(), StackBounds { low: 0, high: usize::MAX }).unwrap();
        let metadata = generated_column_metadata(&info);
        (info, metadata)
    }

    #[test]
    fn identifies_storage_roles_and_validates_column_references() {
        use GeneratedColumnReferences as References;
        use GeneratedColumnRole as Role;

        let (info, metadata) = inspect(b"(VEC_VECTOR(`value``bytes`))");
        assert!(metadata.role == Role::Vector && metadata.references == References::Valid);
        assert_eq!(info.columns[0].parts, ["value`bytes"]);
        let (_, metadata) = inspect(b"VEC_IVF_PQ_CENTER_VECTOR(v)");
        assert!(metadata.role == Role::IvfCenterVector);
        let (_, metadata) = inspect(b"schema_name.vec_vector(t.v)");
        assert!(metadata.role == Role::Ordinary && metadata.references == References::Qualified);
        let (_, metadata) = inspect(b"word_count(v)");
        assert!(metadata.role == Role::WordCount);
        let (_, metadata) = inspect(b"ABS(v)");
        assert!(metadata.role == Role::Ordinary && metadata.references == References::Valid);
    }
}

fn collect_columns(node: &Node, columns: &mut Vec<ColumnReference>) {
    visit_columns(node, |node| {
        columns.push(ColumnReference {
            parts: node.children.iter()
                .filter(|child| child.kind == Kind::Ident)
                .map(|child| child.text.as_str().to_owned())
                .collect(),
            wildcard: node.children.iter().any(|child| child.kind == Kind::Star),
        });
    });
}

impl crate::Parsed {
    /// Visit the last identifier of each stored expression reference, including repeated occurrences.
    pub fn column_occurrences(&self, mut visit: impl FnMut(Option<&Node>, bool)) {
        visit_columns(self.root(), |column| {
            let parts = column.column_path().unwrap_or_default();
            visit(parts.last(), parts.len() > 1);
        });
    }
}

fn visit_columns(node: &Node, mut visit: impl FnMut(&Node)) {
    let mut pending = vec![node];
    while let Some(node) = pending.pop() {
        if node.kind == Kind::Column {
            visit(node);
        }
        pending.extend(node.children.iter().rev());
    }
}

pub fn embedded_sql_references(statement: &Node) -> Vec<ast::SqlReference<'_>> {
    fn visit<'a>(node: &'a Node, bound: &mut Vec<&'a str>, references: &mut Vec<ast::SqlReference<'a>>) {
        use ast::{SqlReference, SqlReferenceKind as Role};
        if node.kind == Kind::Lambda {
            let outer = bound.len();
            bound.extend(crate::expression::lambda_parameters(node).iter().map(|name| name.text.as_str()));
            visit(crate::expression::lambda_body(node), bound, references);
            bound.truncate(outer);
            return;
        }
        if node.kind == Kind::InsertColumns {
            for target in &node.children {
                if let Some((_, path)) = target.array_assignment_target() {
                    for key in path.iter().filter(|part| part.kind != Kind::Ident) {
                        visit(key, bound, references);
                    }
                }
            }
            return;
        }
        if node.kind == Kind::Assignment {
            if let Some((_, path)) = crate::query::assignment_target(node).array_assignment_target() {
                for key in path.iter().filter(|part| part.kind != Kind::Ident) {
                    visit(key, bound, references);
                }
            }
            visit(crate::query::assignment_value(node), bound, references);
            return;
        }
        if matches!(node.kind, Kind::IntoVariables | Kind::TrailingIntoVariables) {
            references.push(SqlReference {
                kind: Role::Into,
                node,
            });
            return;
        }
        if node.kind == Kind::Diagnostics {
            let arguments = std::iter::once(crate::command::diagnostics_condition(node))
                .chain(crate::command::diagnostics_items(node).iter().map(crate::command::diagnostics_target));
            for argument in arguments {
                if argument.kind == Kind::Ident {
                    references.push(SqlReference {
                        kind: Role::Column,
                        node: argument,
                    });
                } else {
                    visit(argument, bound, references);
                }
            }
            return;
        }
        let column_argument = node.kind == Kind::DefaultValue
            || node.kind == Kind::Function
                && crate::expression::call_qualifiers(node).is_empty()
                && crate::expression::call_name(node).eq_ignore_ascii_case("values");
        if !column_argument {
            for child in &node.children {
                visit(child, bound, references);
            }
        }
        if !bound.is_empty() {
            let column = if node.kind == Kind::Projection
                && crate::query::projection_alias_form(node) == crate::AliasForm::Absent
            {
                crate::query::projection_expression(node)
            } else {
                node
            };
            if column.kind == Kind::Column && !crate::query::name_is_wildcard(column) {
                let names = crate::query::name_parts(column);
                if names.len() == 1 && bound.contains(&names[0].text.as_str()) {
                    return;
                }
            }
        }
        let kind = match node.kind {
            Kind::Parameter => Role::Parameter,
            Kind::Column => Role::Column,
            Kind::Relation => Role::Relation,
            Kind::Function => Role::Function,
            Kind::Projection => Role::Projection,
            _ => return,
        };
        references.push(SqlReference { kind, node });
    }
    let mut references = Vec::new();
    visit(statement, &mut Vec::new(), &mut references);
    references
}

pub fn syntax_literals(syntax: &Node) -> Vec<ast::LiteralReference<'_>> {
    fn collect<'a>(node: &'a Node, literals: &mut Vec<ast::LiteralReference<'a>>) {
        if crate::expression::is_literal(node) {
            literals.push(ast::LiteralReference { node });
        } else {
            for child in &node.children {
                collect(child, literals);
            }
        }
    }
    let mut literals = Vec::new();
    collect(syntax, &mut literals);
    literals
}
