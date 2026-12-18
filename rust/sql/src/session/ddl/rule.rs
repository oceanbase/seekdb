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

//! Bind OLD and NEW in stored rule definitions.

pub(super) fn image_expression(node: &parser::Node) -> Option<catalog::ImageExpression> {
    use parser::BinaryOperator::*;
    use sql_types::postgres::Comparison;
    let image = |value: &parser::Node| match value.column_path()? {
        [name] if name.as_text() == b"old" => Some(true),
        [name] if name.as_text() == b"new" => Some(false),
        _ => None,
    };
    if let Some(old) = image(node) {
        return Some(catalog::ImageExpression::Row { old });
    }
    let (op, left, right) = node.binary_expression()?;
    let op = match op {
        Equal => Comparison::Eq,
        NotEqual => Comparison::Ne,
        Less => Comparison::Lt,
        LessEqual => Comparison::Le,
        Greater => Comparison::Gt,
        GreaterEqual => Comparison::Ge,
        _ => return None,
    };
    let (a, b) = (left.row_expression()?, right.row_expression()?);
    if a.len() != b.len() || a.is_empty() {
        return None;
    }
    let pairs = a
        .iter()
        .zip(b)
        .map(|(x, y)| Some((image(x)?, image(y)?)))
        .collect::<Option<_>>()?;
    Some(catalog::ImageExpression::Compare { op, pairs })
}
