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

//! A strict equality on a null-extended projection rejects every unmatched
//! right row. Its inputs can therefore be rebound below the right join.
//! Factor the independent, locally filtered table out of the lateral loop.
use physical_plan::OperatorKind;
use super::*;

struct Rewrite {
    prefix: usize,
    equality: Arc<PhysicalExpr>,
    local: Arc<PhysicalExpr>,
}

pub(super) fn operands(
    test: &PhysicalExpr,
) -> Option<(query::Comparison, &Arc<PhysicalExpr>, &Arc<PhysicalExpr>)> {
    let (op, a, b) = match test.kind() {
        Kind::Call {
            function,
            arguments,
            volatility: Volatility::Immutable,
            ..
        } => {
            if !function.is_strict() {
                return None;
            }
            let [a, b] = arguments.as_ref() else {
                return None;
            };
            (function.comparison()?, a, b)
        }
        Kind::NativeCompare(op, _, a, b) => (*op, a, b),
        _ => return None,
    };
    crate::access::signed_key_pair(a.result_type(), b.result_type())
        .then_some((op, a, b))
}

fn plain<T, I>(c: &JoinCondition<T, I>) -> bool {
    c.on_probes.is_empty()
        && c.output == JoinOutput::Matches
        && c.left_nulls.is_none()
        && c.predicates.is_empty()
}

impl Rewrite {
    fn inspect<T, I>(root: &Node<T, I>, slots: &[Vec<u64>]) -> Option<Self> {
        let [first, output] = slots else { return None };
        let prefix = first.len();
        let Node { kind: OperatorKind::Join {
            condition: top,
            inner: Inner::Query(q),
            method: JoinMethod::NestedLoop { probe: None },
            ..
        }, .. } = root
        else {
            return None;
        };
        if !top.lateral || top.parent_width != 0 || !plain(top) || top.reuse != InnerReuse::Scan {
            return None;
        }
        let (input, items) = shape::projection(&q.root)?;
        if output.len() != items.len() || !items.iter().all(|i| matches!(i, Item::Constant(..))) {
            return None;
        }
        let Node { kind: OperatorKind::Filter { input, predicates }, .. } = input else {
            return None;
        };
        let [test] = predicates.as_slice() else {
            return None;
        };
        let Node { kind: OperatorKind::BindOuter { input }, .. } = &**input else {
            return None;
        };
        let Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Table(_),
            condition: c,
            method: JoinMethod::NestedLoop { probe: None },
        }, .. } = &**input
        else {
            return None;
        };
        if c.lateral || !c.on_probes.is_empty() || c.output != JoinOutput::Matches {
            return None;
        }
        let (input, fields) = shape::projection(outer)?;
        if c.left_nulls != Some(fields.len())
            || !fields.iter().all(|i| matches!(i, Item::Forward(_)))
        {
            return None;
        }
        let Node { kind: OperatorKind::BindOuter { input }, .. } = input else {
            return None;
        };
        let Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Table(_),
            condition: product,
            method: JoinMethod::NestedLoop { probe: None },
        }, .. } = &**input
        else {
            return None;
        };
        if !plain(product)
            || product.lateral
            || !matches!(&**outer, Node { kind: OperatorKind::Scan { .. }, .. })
            || !matches!(product.reuse, InnerReuse::Scan | InnerReuse::Materialize)
        {
            return None;
        }
        // Both operands have to come from the nullable projection. Its
        // forward slots address the concatenation of parent and product.
        let (query::Comparison::Eq, a, b) = operands(test)? else {
            return None;
        };
        let source = |i: usize| {
            let Item::Forward(slot) = fields.get(i.checked_sub(prefix)?)? else {
                return None;
            };
            Some(slot.0)
        };
        if (source(a.input_slot()?.0)? < prefix) == (source(b.input_slot()?.0)? < prefix) {
            return None;
        }
        let equality = remap(test, &source)?;
        let [on] = c.predicates.as_slice() else {
            return None;
        };
        let (_, a, b) = operands(on)?;
        if !matches!(
            (a.kind(), b.kind()),
            (Kind::Input(_), Kind::Constant(_)) | (Kind::Constant(_), Kind::Input(_))
        ) {
            return None;
        }
        let local = remap(on, &|i| {
            i.checked_sub(c.parent_width + fields.len())
                .map(|j| prefix + output.len() + j)
        })?;
        Some(Self {
            prefix,
            equality,
            local,
        })
    }
}

pub(super) fn reduce<T, I>(root: &mut Node<T, I>, slots: &[Vec<u64>]) -> Result<(), Unsupported> {
    let Some(rewrite) = Rewrite::inspect(root, slots) else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Join {
        inner: Inner::Query(q),
        ..
    }, .. } = root
    else {
        return Err(Unsupported);
    };
    let Node { kind: OperatorKind::Projection { input, .. }, .. } = &mut q.root else {
        return Err(Unsupported);
    };
    let Node { kind: OperatorKind::Filter { input: bound, .. }, .. } = &mut **input else {
        return Err(Unsupported);
    };
    let Node { kind: OperatorKind::BindOuter { input: right }, .. } = &mut **bound else {
        return Err(Unsupported);
    };
    let Node { kind: OperatorKind::Join {
        outer,
        inner,
        mut condition,
        method,
    }, .. } = std::mem::replace(&mut **right, Node::draft(OperatorKind::OneRow))
    else {
        return Err(Unsupported);
    };
    let Node { kind: OperatorKind::Projection {
        input: projected, ..
    }, .. } = *outer
    else {
        return Err(Unsupported);
    };
    let Node { kind: OperatorKind::BindOuter { input: mut product }, .. } = *projected else {
        return Err(Unsupported);
    };
    let Node { kind: OperatorKind::Join { condition: c, .. }, .. } = &mut *product else {
        return Err(Unsupported);
    };
    c.parent_width = rewrite.prefix;
    c.predicates = physical_expr::ExpressionGroup::predicates(vec![rewrite.equality]);
    c.reuse = InnerReuse::Materialize;
    *input = product;
    let width = rewrite.prefix + q.output.len();
    condition.reuse = InnerReuse::Filtered { outer_width: width };
    condition.left_nulls = None;
    condition.parent_width = 0;
    condition.predicates = physical_expr::ExpressionGroup::predicates(vec![rewrite.local]);
    let outer = Box::new(std::mem::replace(root, Node::draft(OperatorKind::OneRow)));
    *root = Node::draft(OperatorKind::Projection {
        input: Box::new(Node::draft(OperatorKind::Join {
            outer,
            inner,
            condition,
            method,
        })),
        expressions: Projection::Prefix(width),
    });
    Ok(())
}
