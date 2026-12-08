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

use sql_parser::{Node, NodeKind, VectorMetric, query};
use sql_types::{IntegerType::Signed, IntegerWidth::Bits64};

use crate::{ArrayFunction, BoundOrder, Expression, OutputColumn, ValueRef};
use crate::types::{ArrayElement, BINARY_COLLATION, ColumnType, ScalarType};

pub use sql_logical_plan::VectorFunction;

#[derive(Debug, Default, PartialEq)]
pub struct VectorQueryOptions {
    pub ef_search: Option<i32>,
    pub refine_k: Option<f32>,
    pub drop_ratio_search: Option<f32>,
    pub similarity: Option<f32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VectorQueryOptionError {
    InvalidArgument,
    Duplicate,
    InvalidNumber,
    RefineKOutOfRange,
    DropRatioOutOfRange,
}

pub fn approximate_query_has_valid_shape(query: query::Query<'_>) -> bool {
    !query.is_approximate()
        || (query.order().len() > 0
            && query.limit().is_some()
            && !query.sources().is_empty()
            && query.set_query().is_none())
}

pub fn bind_vector_query_options(
    query: query::Query<'_>,
) -> Result<VectorQueryOptions, VectorQueryOptionError> {
    use VectorQueryOptionError as Error;

    let mut options = VectorQueryOptions::default();
    for (name, value) in query.vector_parameters() {
        // Numeric nodes retain the exact token. An identifier's text can be unquoted
        // by the parser, so it must never be used as a numeric spelling.
        let spelling = (value.kind() == NodeKind::Number)
            .then(|| str::from_utf8(value.as_text()).ok()).flatten().unwrap_or_default();
        if name.eq_ignore_ascii_case("ef_search") {
            if options.ef_search.is_some() {
                return Err(Error::Duplicate);
            }
            let value = spelling.parse::<i32>().ok()
                .filter(|value| (1..=160_000).contains(value))
                .filter(|_| spelling.bytes().all(|byte| byte.is_ascii_digit()))
                .ok_or(Error::InvalidArgument)?;
            options.ef_search = Some(value);
        } else {
            let (target, minimum, maximum, range_error) = if name.eq_ignore_ascii_case("refine_k") {
                (&mut options.refine_k, 1.0, 1000.0, Error::RefineKOutOfRange)
            } else if name.eq_ignore_ascii_case("drop_ratio_search") {
                (&mut options.drop_ratio_search, 0.0, 0.9, Error::DropRatioOutOfRange)
            } else if name.eq_ignore_ascii_case("similarity") {
                (&mut options.similarity, 0.0, 1.0, Error::InvalidArgument)
            } else {
                return Err(Error::InvalidArgument);
            };
            if target.is_some() {
                return Err(Error::Duplicate);
            }
            let value = spelling.parse::<f64>().ok()
                .filter(|value| value.is_finite()).ok_or(Error::InvalidNumber)?;
            if !(minimum..=maximum).contains(&value) {
                return Err(range_error);
            }
            *target = Some(value as f32);
        }
    }
    Ok(options)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApproximateFunction {
    Unsupported,
    Distance,
    InnerProduct,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApproximateOperand {
    Constant,
    Column,
    Unsupported,
    Missing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ApproximateSortStatus {
    Bound,
    MultipleOrderItems,
    UnsupportedFunction,
    UnsupportedOperand,
    MissingOperand,
    MissingConstant,
}

pub(crate) struct ApproximateSort {
    pub(crate) status: ApproximateSortStatus,
    // Check the catalog for columns before reporting the first invalid operand.
    pub(crate) operand_prefix: usize,
    pub(crate) can_use_index: bool,
}

pub(crate) struct BoundApproximate {
    pub(crate) sort: Option<ApproximateSort>,
    pub(crate) options: Result<VectorQueryOptions, VectorQueryOptionError>,
}

pub(crate) fn classify_approximate_sort(
    order_count: usize,
    function: ApproximateFunction,
    operands: impl IntoIterator<Item = ApproximateOperand>,
) -> ApproximateSort {
    use ApproximateSortStatus as Status;
    if order_count != 1 || function == ApproximateFunction::Unsupported {
        return ApproximateSort {
            status: if order_count != 1 { Status::MultipleOrderItems } else { Status::UnsupportedFunction },
            operand_prefix: 0,
            can_use_index: false,
        };
    }
    let mut has_constant = false;
    let mut operand_prefix = 0;
    for operand in operands {
        match operand {
            ApproximateOperand::Constant => has_constant = true,
            ApproximateOperand::Column => (),
            ApproximateOperand::Unsupported | ApproximateOperand::Missing => {
                return ApproximateSort {
                    status: if operand == ApproximateOperand::Missing {
                        Status::MissingOperand
                    } else {
                        Status::UnsupportedOperand
                    },
                    operand_prefix,
                    can_use_index: false,
                };
            }
        }
        operand_prefix += 1;
    }
    ApproximateSort {
        status: if has_constant { Status::Bound } else { Status::MissingConstant },
        operand_prefix,
        can_use_index: has_constant && function == ApproximateFunction::Distance,
    }
}

pub(crate) fn classify_bound_approximate_sort(
    order: &[BoundOrder],
    projection: &[OutputColumn<'_>],
) -> Option<ApproximateSort> {
    let [order_item] = order else {
        return Some(classify_approximate_sort(order.len(), ApproximateFunction::Unsupported, []));
    };
    let expression = if let Expression::OutputColumn { index, .. } = &order_item.expression {
        &projection.get(*index)?.expression
    } else {
        &order_item.expression
    };
    let Expression::VectorCall { function, operands, .. } = expression else {
        return Some(classify_approximate_sort(1, ApproximateFunction::Unsupported, []));
    };
    let function = match function {
        VectorFunction::L2Distance | VectorFunction::L2Squared | VectorFunction::CosineDistance
        | VectorFunction::NegativeInnerProduct => ApproximateFunction::Distance,
        VectorFunction::InnerProduct => ApproximateFunction::InnerProduct,
        _ => return Some(classify_approximate_sort(1, ApproximateFunction::Unsupported, [])),
    };
    let [left, right] = operands.as_ref() else { return None };
    Some(classify_approximate_sort(1, function, [bound_approximate_operand(left)?, bound_approximate_operand(right)?]))
}

fn bound_approximate_operand(expression: &Expression) -> Option<ApproximateOperand> {
    if matches!(expression, Expression::Column(ValueRef::Column(_))) {
        Some(ApproximateOperand::Column)
    } else if is_bound_vector_constant(expression) {
        Some(ApproximateOperand::Constant)
    } else {
        // Computed inputs can acquire constant or column flags during materialization.
        None
    }
}

fn is_bound_vector_constant(expression: &Expression) -> bool {
    match expression {
        Expression::Null | Expression::Literal(_) | Expression::SignedInteger { .. }
        | Expression::UnsignedInteger { .. } | Expression::Parameter(_) => true,
        Expression::ArrayCall { function: ArrayFunction::Construct, operands, .. } => {
            operands.iter().all(is_bound_vector_constant)
        }
        _ => false,
    }
}

pub(crate) trait BindVector: Sized {
    fn read(node: &Node) -> Option<(Self, &[Node], VectorMetric)>;
}

impl BindVector for VectorFunction {
    fn read(node: &Node) -> Option<(Self, &[Node], VectorMetric)> {
        if let Some((similarity, arguments, metric)) = node.vector_metric_call() {
            let function = if similarity { Self::Similarity } else { Self::Distance };
            return Some((function, arguments, metric));
        }
        let (name, arguments) = node.unqualified_function()?;
        [
            ("vector_dims", Self::Dimensions, 1),
            ("vector_norm", Self::Norm, 1),
            ("l1_distance", Self::L1Distance, 2),
            ("l2_distance", Self::L2Distance, 2),
            ("l2_squared", Self::L2Squared, 2),
            ("cosine_distance", Self::CosineDistance, 2),
            ("inner_product", Self::InnerProduct, 2),
            ("negative_inner_product", Self::NegativeInnerProduct, 2),
            ("l2_similarity", Self::L2Similarity, 2),
            ("cosine_similarity", Self::CosineSimilarity, 2),
            ("inner_product_similarity", Self::InnerProductSimilarity, 2),
        ].into_iter().find_map(|(builtin, function, arity)| {
            (arguments.len() == arity && name.eq_ignore_ascii_case(builtin))
                .then_some((function, arguments, VectorMetric::Unspecified))
        })
    }
}

pub(crate) fn bind_vector_call(
    function: VectorFunction,
    metric: VectorMetric,
    mut operands: Vec<Expression>,
) -> Option<Expression> {
    if !operands.iter().all(is_vector_operand) {
        return None;
    }
    if let Some(metric) = metric_code(metric) {
        operands.push(Expression::SignedInteger { value: metric, length: 1, precision: 1 });
    }
    let (scalar, precision, scale, length) = if function == VectorFunction::Dimensions {
        (ScalarType::Integer(Signed(Bits64)), 20, 0, 20)
    } else {
        (ScalarType::Float64, -1, -1, -1)
    };
    let ty = Some(ColumnType {
        scalar,
        nullable: true,
        precision,
        scale,
        length,
        length_in_characters: false,
        collation: BINARY_COLLATION,
    });
    Some(Expression::VectorCall { function, operands: operands.into_boxed_slice(), ty })
}

fn is_vector_operand(expression: &Expression) -> bool {
    match expression {
        Expression::Null | Expression::Parameter(_) => true,
        Expression::ArrayCall { function: ArrayFunction::Construct, operands, .. } => {
            operands.iter().all(is_numeric_array_element)
        }
        _ => expression.scalar_type().is_some_and(|ty| {
            matches!(ty.scalar, ScalarType::DenseVector(_) | ScalarType::SparseVector | ScalarType::Array {
                    depth: 1,
                    element: ArrayElement::Integer(_) | ArrayElement::Float32 | ArrayElement::Float64
                        | ArrayElement::UnsignedFloat32 | ArrayElement::UnsignedFloat64,
                }
                | ScalarType::Character | ScalarType::Varchar | ScalarType::TinyText
                | ScalarType::Text | ScalarType::MediumText | ScalarType::LongText)
        }),
    }
}

fn is_numeric_array_element(expression: &Expression) -> bool {
    match expression {
        Expression::Null | Expression::Parameter(_) => true,
        Expression::Negate(inner) => is_numeric_array_element(inner),
        _ => expression.scalar_type().is_some_and(|ty| ty.scalar.is_numeric()),
    }
}

pub(crate) fn metric_code(metric: VectorMetric) -> Option<i64> {
    match metric {
        VectorMetric::Cosine => Some(0),
        VectorMetric::Dot => Some(1),
        VectorMetric::Euclidean => Some(2),
        VectorMetric::Manhattan => Some(3),
        _ => None,
    }
}


pub(crate) enum AnnBindingError {
    Unsupported,
    InvalidArgument,
}

pub(crate) fn bind_native_ann(
    query: &crate::BoundQuery<'_>,
) -> Result<sql_logical_plan::AnnOrder, AnnBindingError> {
    use AnnBindingError::{InvalidArgument, Unsupported};
    let approximate = query.approximate.as_ref().ok_or(Unsupported)?;
    if !approximate.sort.as_ref().is_some_and(|sort| {
        sort.status == ApproximateSortStatus::Bound && sort.can_use_index
    }) {
        return Err(Unsupported);
    }
    let [order] = query.order.as_slice() else { return Err(Unsupported) };
    if order.descending {
        return Err(Unsupported);
    }
    let expression = match &order.expression {
        Expression::OutputColumn { index, .. } => &query.projection.get(*index).ok_or(Unsupported)?.expression,
        expression => expression,
    };
    let Expression::VectorCall { function: VectorFunction::L2Distance, operands, .. } = expression else {
        return Err(Unsupported);
    };
    let [left, right] = operands.as_ref() else { return Err(Unsupported) };
    let (column, literal) = match (left, right) {
        (Expression::Column(ValueRef::Column(column)), Expression::Literal(literal))
        | (Expression::Literal(literal), Expression::Column(ValueRef::Column(column))) => (*column, literal),
        _ => return Err(Unsupported),
    };
    let ScalarType::DenseVector(dimension) = column.ty.scalar else { return Err(Unsupported) };
    if literal.form != sql_logical_plan::LiteralForm::Text {
        return Err(Unsupported);
    }
    let json::Document::Array(values) = json::parse(
        &literal.bytes, json::ParseOptions { max_depth: 1, ..Default::default() },
    ).map_err(|_| InvalidArgument)? else {
        return Err(InvalidArgument);
    };
    if values.len() != usize::from(dimension) {
        return Err(InvalidArgument);
    }
    let vector = values.into_iter().map(|value| {
        let component = match value {
            json::Document::Number(json::Number::F64(value)) => value as f32,
            json::Document::Number(json::Number::I64(value)) => value as f32,
            json::Document::Number(json::Number::U64(value)) => value as f32,
            _ => return Err(InvalidArgument),
        };
        component.is_finite().then_some(component).ok_or(InvalidArgument)
    }).collect::<Result<Box<_>, _>>()?;
    let options = approximate.options.as_ref().map_err(|_| InvalidArgument)?;
    if options.refine_k.is_some() || options.drop_ratio_search.is_some() || options.similarity.is_some() {
        return Err(Unsupported);
    }
    Ok(sql_logical_plan::AnnOrder { column, vector, ef_search: options.ef_search.map(|value| value as u32) })
}
