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

//! Index access bounds are independent of the row filter that rechecks them.
use super::{expressions, Access, Relation, Slots};
use physical_expr::{PhysicalExpr, PhysicalExprKind as Expr};
use physical_plan::{HeapFetch, IndexSearch};
use sql_types::postgres::Comparison;
use std::sync::Arc;

#[derive(Default, PartialEq)]
pub(super) struct Index {
    pub name: String,
    pub covering: bool,
    pub backward: bool,
    pub bitmap: bool,
    pub condition: Option<String>,
    pub bounds: Vec<Bound>,
    pub probe_condition: Option<String>,
    // Ordinal of the Filter expression already shown as an access test.
    pub condition_slot: Option<usize>,
    pub recheck_removed: Option<f64>,
    // Unlike other covering paths this cursor returns one scalar,
    // not a full row populated at the original column positions.
    pub endpoint_slot: Option<usize>,
}

#[derive(PartialEq)]
pub(super) struct Bound {
    slot: usize,
    comparison: Comparison,
    value: values::ScalarValue,
}

impl Bound {
    // Compare the physical operands, never the printed condition. At the
    // limits of i64 a saturated cursor bound still needs its strict test.
    fn covers(&self, access: &Access<'_>, test: &PhysicalExpr) -> bool {
        use Comparison::*;
        let Some((op, l, r)) = expressions::comparison(test) else {
            return false;
        };
        let (field, op, value) = if matches!(l.kind(), Expr::Constant(_) | Expr::Parameter { .. }) {
            let reversed = match op {
                Lt => Gt,
                Le => Ge,
                Gt => Lt,
                Ge => Le,
                other => other,
            };
            (r, reversed, l)
        } else {
            (l, op, r)
        };
        let literal = match value.kind() {
            Expr::Constant(literal) => literal,
            Expr::Parameter { slot } => {
                let (super::Parameters::Values(values) | super::Parameters::Write(values, _)) =
                    access.parameters
                else {
                    return false;
                };
                let Some(value) = values.get(*slot) else {
                    return false;
                };
                value
            }
            _ => return false,
        };
        let field = match field.kind() {
            Expr::Convert { input } | Expr::BinaryCast { input }
                if field.result_type().oid() == sql_types::Oid::TEXT
                    && input.result_type().oid() == sql_types::Oid::TEXT =>
            {
                input.as_ref()
            }
            _ => field,
        };
        if !matches!(field.kind(), Expr::Input(slot) if slot.0 == self.slot) {
            return false;
        }
        if !value.result_type().is_signed_integer() {
            return self.comparison == Eq
                && op == Eq
                && matches!(
                    value.result_type().oid(),
                    sql_types::Oid::TEXT | sql_types::Oid::NAME | sql_types::Oid::VARCHAR
                )
                && literal == &self.value;
        }
        let (Ok(Some(n)), Ok(Some(bound))) = (literal.as_i64(), self.value.as_i64()) else {
            return false;
        };
        match (self.comparison, op) {
            (Ge, Gt) => n.checked_add(1) == Some(bound),
            (Le, Lt) => n.checked_sub(1) == Some(bound),
            (a, b) => a == b && n == bound,
        }
    }
}

pub(super) fn disabled(access: &Access<'_>, index: Option<&Index>) -> bool {
    use variables::Key;
    let Some((_, settings)) = access.settings else {
        return false;
    };
    match index {
        None => !settings.boolean(Key::EnableSeqscan),
        Some(idx) if idx.bitmap => !settings.boolean(Key::EnableBitmapscan),
        Some(idx) => {
            !settings.boolean(Key::EnableIndexscan)
                || idx.covering && !settings.boolean(Key::EnableIndexonlyscan)
        }
    }
}

// Covering cursors fill a full-width row with NULL placeholders.
// Keep physical offsets stable without advertising unread fields.
pub(super) fn mask_unread(
    table: &catalog::Relation,
    oid: catalog::Oid,
    relation: &Relation,
    slots: &mut Slots,
) -> Option<()> {
    let target = table.index_target(oid).ok()?;
    let codec = table.codec();
    let primary = codec.primary_slots();
    for (slot, id) in slots.iter_mut().zip(&relation.ids) {
        if slot.as_ref().and_then(expressions::Label::text).is_none() {
            continue;
        }
        let column = *table.leaf_ids(std::slice::from_ref(id)).ok()?.first()?;
        if !primary.iter().any(|&slot| codec.columns()[slot].id == column)
            && column != target.column
            && !target.parts.iter().any(|part| match part {
                row_store::KeyPart::Column(i, ..) | row_store::KeyPart::RecordImage(i, ..) => {
                    codec.columns().get(*i).is_some_and(|c| c.id == column)
                }
                row_store::KeyPart::Included(id) => *id == column,
                row_store::KeyPart::Expression(..) | row_store::KeyPart::Record(..) => false,
            })
        {
            *slot = None;
        }
    }
    Some(())
}

impl Index {
    pub(super) fn write_lookup(name: &[u8], slot: usize, field: &str, value: i64) -> Option<Self> {
        Some(Self {
            name: std::str::from_utf8(name).ok()?.to_owned(),
            condition: Some(format!("({field} = {value})")),
            bounds: vec![Bound {
                slot,
                comparison: Comparison::Eq,
                value: values::ScalarValue::bigint(value),
            }],
            ..Self::default()
        })
    }

    // Posting keys and deduplicated points do not retain the expression,
    // casts or NULLs of the executor's recheck.
    fn bind_recheck(
        &mut self,
        access: &Access<'_>,
        test: &PhysicalExpr,
        labels: &Slots,
        outer: Option<&Slots>,
    ) -> Option<()> {
        let term = |expr: &PhysicalExpr| expressions::term(access, expr, labels, outer, 0);
        self.condition = Some(term(test)?);
        let test = match test.kind() {
            Expr::Truth(inner) => inner.as_ref(),
            _ => test,
        };
        // JSON containment probes the document side of a reversed operator.
        if let Expr::Call {
            function,
            arguments,
            ..
        } = test.kind()
        {
            if function.oid() == sql_types::postgres::builtins::procedure::JSONB_CONTAINED {
                let [query, field] = arguments.as_ref() else {
                    return None;
                };
                self.probe_condition = Some(format!("({} @> {})", term(field)?, term(query)?));
            }
        }
        Some(())
    }

    pub fn scan(
        access: &Access<'_>,
        table: &catalog::Relation,
        relation: &Relation,
        labels: &Slots,
        oid: catalog::Oid,
        key: &IndexSearch,
        outer: Option<&Slots>,
        tests: &[Arc<PhysicalExpr>],
    ) -> Option<Self> {
        use Comparison::*;
        let selected = table.logical_indexes().find(|i| i.oid == oid)?;
        let clustered = table.primary_index_oid() == Some(oid);
        let mut index = Self {
            name: std::str::from_utf8(selected.name).ok()?.to_owned(),
            ..Self::default()
        };
        if let IndexSearch::Tuple(key) = key {
            (index.covering, index.backward) = match key.heap {
                None | Some(HeapFetch::CoveredPrefix) => (!key.bitmap, false),
                Some(HeapFetch::CoveredBackward) => (true, true),
                Some(HeapFetch::Member { covered, .. }) => (covered, false),
                Some(HeapFetch::Range { predicate, covered_slot, .. }) => {
                    index.covering = covered_slot.is_some();
                    index.condition_slot = Some(predicate);
                    index.bind_recheck(access, tests.get(predicate)?, labels, outer)?;
                    return Some(index);
                }
                Some(HeapFetch::BitmapRecheck { predicate, points: true }) if selected.partial => {
                    index.condition_slot = Some(predicate);
                    (false, false)
                }
                Some(HeapFetch::BitmapRecheck { predicate, .. }) => {
                    index.bitmap = true;
                    index.condition_slot = Some(predicate);
                    index.bind_recheck(access, tests.get(predicate)?, labels, outer)?;
                    return Some(index);
                }
                Some(
                    HeapFetch::Ordered
                    | HeapFetch::Condition(_)
                    | HeapFetch::BoundedRange
                    | HeapFetch::NamePrefix(_)
                    | HeapFetch::BitmapPoints,
                ) => (false, false),
                Some(HeapFetch::BitmapIntersection) => return None,
            };
            // Clustered probes read projected base rows even for a
            // key-only request. Only Endpoint returns a scalar directly.
            index.covering &= !clustered;
            index.bitmap = key.bitmap;
            if let Some(HeapFetch::Condition(position)) = key.heap {
                let field = table
                    .codec()
                    .columns()
                    .iter()
                    .find(|f| f.id == selected.column);
                if selected.column == 0
                    || field.is_some_and(|f| {
                        let oid = f.column_type.sql_type.oid();
                        matches!(oid, sql_types::Oid::BPCHAR | sql_types::Oid::BOOL) || row_store::integer_array(oid)
                    })
                {
                    // Use the unpadded BPCHAR value, array or indexed expression.
                    let (op, left, right) = expressions::comparison(tests.get(position)?)?;
                    let (key_expr, value) = if matches!(right.kind(), Expr::Input(_)) {
                        (right, left)
                    } else {
                        (left, right)
                    };
                    let term =
                        |expr: &PhysicalExpr| expressions::term(access, expr, labels, outer, 0);
                    index.condition = Some(format!(
                        "({} {} {})",
                        term(key_expr)?,
                        key.comparison.symbol(),
                        term(value)?
                    ));
                    if op == Eq && key.comparison == Eq {
                        index.condition_slot = Some(position);
                    }
                    return Some(index);
                }
            }
            if key.bound.is_empty() {
                return Some(index);
            }
        }
        let column = selected.column;
        let key_id = |position: usize| {
            let id = if position == 0 {
                column
            } else if clustered {
                let codec = table.codec();
                codec.columns().get(*codec.primary_slots().get(position)?)?.id
            } else {
                let target = table.index_target(oid).ok()?;
                let row_store::KeyPart::Column(slot, ..) = target.parts.get(position)? else {
                    return None;
                };
                table.codec().columns().get(*slot)?.id
            };
            Some(id)
        };
        let key_name = |position| {
            labels
                .get(relation.index_slot(table, key_id(position)?)?)?
                .as_ref()?
                .text()
        };
        // A direct outer member (including a fixed prefix of an OuterTuple)
        // is bound as a value of the corresponding index column by the reader.
        let member = |position, slot: &physical_expr::InputSlot| {
            let label = outer?.get(slot.0)?.as_ref()?;
            if label.text().is_none() {
                let id = key_id(position)?;
                let field = table.codec().columns().iter().find(|f| f.id == id)?;
                let super::Label::Constant(cell) = label else {
                    return None;
                };
                cell.bind(access, &field.column_type.sql_type)?;
            }
            label.text()
        };
        let parameter = |slot: &physical_expr::InputSlot| member(0, slot);
        // These are access bounds supplied by the outer row. Keep separate
        // executor predicates as rechecks, including differently typed casts.
        index.condition = match key {
            IndexSearch::ParameterPrefix { parameter, bitmap, .. } => {
                let slot = relation.index_slot(table, column)?;
                let (position, value) = tests.iter().enumerate().find_map(|(position, test)| {
                    let (Eq, left, right) = expressions::comparison(test)? else { return None };
                    let (field, value) = if matches!(left.kind(), Expr::Input(_)) {
                        (left, right)
                    } else {
                        (right, left)
                    };
                    (matches!(field.kind(), Expr::Input(input) if input.0 == slot)
                        && matches!(value.kind(), Expr::Parameter { slot } if slot == parameter))
                        .then_some((position, value))
                })?;
                index.condition_slot = Some(position);
                index.bitmap = *bitmap;
                Some(format!("({} = {})", key_name(0)?, expressions::term(access, value, labels, outer, 0)?))
            }
            IndexSearch::Outer {
                slot,
                position,
                covered,
            } => {
                index.covering = *covered;
                // Expression keys have no column ID. Ask for the selected
                // index's bound key, never the surrounding join predicate.
                let expression;
                let name = if *position == 0 && column == 0 {
                    expression = access
                        .resolver()
                        .ok()?
                        .index_definition(oid, 1, true)
                        .ok()??;
                    expression.as_str()
                } else {
                    key_name(*position)?
                };
                Some(format!("({name} = {})", member(*position, slot)?))
            }
            IndexSearch::OuterSigned { slot, comparison }
            | IndexSearch::OuterRange { slot, comparison } => {
                index.covering = matches!(key, IndexSearch::OuterRange { .. });
                Some(format!(
                    "({} {} {})",
                    key_name(0)?,
                    comparison.symbol(),
                    parameter(slot)?
                ))
            }
            IndexSearch::OuterTuple { slots, covered } => {
                index.covering = *covered;
                let terms = slots
                    .iter()
                    .enumerate()
                    .map(|(i, s)| Some(format!("({} = {})", key_name(i)?, member(i, s)?)))
                    .collect::<Option<Vec<_>>>()?;
                match terms.as_slice() {
                    [] => return None,
                    [term] => Some(term.clone()),
                    _ => Some(format!("({})", terms.join(" AND "))),
                }
            }
            IndexSearch::OuterCoalesce(slots) => {
                let args = slots.iter().map(parameter).collect::<Option<Vec<_>>>()?;
                Some(format!(
                    "({} = COALESCE({}))",
                    key_name(0)?,
                    args.join(", ")
                ))
            }
            IndexSearch::OuterBitmap(slot) => {
                index.bitmap = true;
                Some(format!("({} = {})", key_name(0)?, parameter(slot)?))
            }
            IndexSearch::OuterAny(slots) | IndexSearch::OuterBitmapKeys(slots) => {
                // Both readers deduplicate non-null outer values. Only the
                // bitmap reader materializes locators before fetching rows.
                index.bitmap = matches!(key, IndexSearch::OuterBitmapKeys(_));
                index.covering = !index.bitmap;
                let args = slots.iter().map(parameter).collect::<Option<Vec<_>>>()?;
                Some(format!(
                    "({} = ANY (ARRAY[{}]))",
                    key_name(0)?,
                    args.join(", ")
                ))
            }
            IndexSearch::Point(_) | IndexSearch::SignedRange { .. } | IndexSearch::Tuple(_) => None,
            IndexSearch::Endpoint(bounds) => {
                index.covering = true;
                // signed_endpoint complements the key bytes on DESC indexes.
                index.backward = bounds.reverse ^ bounds.descending;
                let position = bounds.prefix.len();
                index.endpoint_slot = Some(relation.index_slot(table, key_id(position)?)?);
                let key = key_name(position)?;
                let mut terms = bounds
                    .prefix
                    .iter()
                    .enumerate()
                    .map(|(i, value)| Some(format!("({} = {value})", key_name(i)?)))
                    .collect::<Option<Vec<_>>>()?;
                if !selected.partial {
                    terms.push(format!("({key} IS NOT NULL)"));
                }
                if bounds.lower != i64::MIN {
                    terms.push(format!("({key} >= {})", bounds.lower));
                }
                if bounds.upper != i64::MAX {
                    terms.push(format!("({key} <= {})", bounds.upper));
                }
                if let Some((slot, op)) = &bounds.parameter {
                    terms.push(format!(
                        "({key} {} {})",
                        op.symbol(),
                        member(position, slot)?
                    ));
                }
                index.condition = match terms.len() {
                    0 => None,
                    1 => terms.pop(),
                    _ => Some(format!("({})", terms.join(" AND "))),
                };
                return Some(index);
            }
        };
        if index.condition.is_some() {
            index.covering &= !clustered;
            return Some(index);
        }
        let mut terms = Vec::new();
        let mut add = |position, comparison: Comparison, value: &values::ScalarValue| {
            let id = key_id(position)?;
            let field = table.codec().columns().iter().find(|f| f.id == id)?;
            let ty = &field.column_type.sql_type;
            let literal = expressions::constant(access, value, ty)?;
            terms.push(format!(
                "({} {} {})",
                key_name(position)?,
                comparison.symbol(),
                literal.text()?
            ));
            if ty.is_signed_integer()
                || matches!(ty.oid(), sql_types::Oid::NAME | sql_types::Oid::TEXT)
            {
                index.bounds.push(Bound {
                    slot: relation.index_slot(table, id)?,
                    comparison,
                    value: value.clone(),
                });
            }
            Some(())
        };
        match key {
            IndexSearch::Point(v) => add(0, Eq, v)?,
            IndexSearch::SignedRange { lower, upper } => {
                if *lower != i64::MIN {
                    add(0, Ge, &values::ScalarValue::bigint(*lower))?;
                }
                if *upper != i64::MAX {
                    add(0, Le, &values::ScalarValue::bigint(*upper))?;
                }
            }
            IndexSearch::Tuple(t) if matches!(t.heap, Some(HeapFetch::BoundedRange)) => {
                let [lower, upper] = t.bound.as_slice() else {
                    return None;
                };
                add(0, Ge, lower)?;
                add(0, Le, upper)?;
            }
            IndexSearch::Tuple(t) if matches!(t.heap, Some(HeapFetch::NamePrefix(_))) => {
                let key = key_name(0)?;
                let literal =
                    |v| expressions::constant(access, v, &sql_types::Oid::TEXT.sql_type());
                terms.push(match t.bound.as_slice() {
                    [v] => format!("({key} = {})", literal(v)?.text()?),
                    [lo, hi] => format!(
                        "(({key} >= {}) AND ({key} < {}))",
                        literal(lo)?.text()?,
                        literal(hi)?.text()?
                    ),
                    _ => return None,
                });
            }
            IndexSearch::Tuple(t)
                if t.comparison == Eq
                    && !matches!(
                        t.heap,
                        Some(HeapFetch::BitmapPoints | HeapFetch::Member { .. })
                    ) =>
            {
                for (position, value) in t.bound.iter().enumerate() {
                    add(position, Eq, value)?;
                }
            }
            IndexSearch::Tuple(t) if t.bound.len() > 1 && t.comparison != Eq => {
                // tuple_range compares one row prefix lexicographically.
                // Preserve the full executor comparison as a residual.
                let mut columns = Vec::new();
                let mut values = Vec::new();
                for (position, value) in t.bound.iter().enumerate() {
                    let id = key_id(position)?;
                    let field = table.codec().columns().iter().find(|f| f.id == id)?;
                    columns.push(key_name(position)?);
                    values.push(
                        expressions::constant(access, value, &field.column_type.sql_type)?
                            .text()?
                            .to_owned(),
                    );
                }
                terms.push(format!(
                    "(ROW({}) {} ROW({}))",
                    columns.join(", "),
                    t.comparison.symbol(),
                    values.join(", ")
                ));
            }
            IndexSearch::Tuple(t) => {
                let position = match t.heap {
                    Some(HeapFetch::Member { position, .. }) => position,
                    _ => 0,
                };
                let [v] = t.bound.as_slice() else { return None };
                add(position, t.comparison, v)?;
            }
            _ => return None,
        }
        index.condition = match terms.len() {
            0 => None,
            1 => terms.pop(),
            _ => Some(format!("({})", terms.join(" AND "))),
        };
        if selected.partial && index.bitmap {
            if let Some(slot) = index.condition_slot {
                let extra = expressions::term(access, tests.get(slot)?, labels, outer, 0)?;
                let probe = index.condition.take()?;
                index.condition = Some(format!("({probe} AND {extra})"));
                index.probe_condition = Some(probe);
            }
        }
        Some(index)
    }

    pub fn residual(
        &self,
        access: &Access<'_>,
        tests: &[Arc<PhysicalExpr>],
        slots: &Slots,
        outer: Option<&Slots>,
    ) -> Option<Vec<String>> {
        tests
            .iter()
            .enumerate()
            .filter(|(i, test)| {
                self.condition_slot != Some(*i)
                    && !self.bounds.iter().any(|b| b.covers(access, test))
            })
            .map(|(_, test)| expressions::term(access, test, slots, outer, 0))
            .collect()
    }
}

impl<'a> super::Description<'a> {
    pub(super) fn bitmap(
        &mut self,
        access: &Access<'_>,
        owner: &'a super::Node,
        table: &catalog::Relation,
        relation: &Relation,
        labels: &Slots,
        outer: Option<&Slots>,
    ) -> Option<(Index, super::Id)> {
        use super::{Operator, Source};
        use physical_plan::{Operator as PhysicalOperator, ScanAccess};
        let PhysicalOperator::Scan { access: path, .. } = owner else {
            return None;
        };
        let mut children = Vec::new();
        let mut conditions = Vec::new();
        let mut add = |oid, values: Vec<String>, comparison: Comparison| {
            let selected = table.logical_indexes().find(|i| i.oid == oid)?;
            let name = std::str::from_utf8(selected.name).ok()?.to_owned();
            let slot = relation.index_slot(table, selected.column)?;
            let column = labels.get(slot)?.as_ref()?.text()?;
            let condition = match values.as_slice() {
                [] => return None,
                [value] => format!("({column} {} {value})", comparison.symbol()),
                _ if comparison == Comparison::Eq => {
                    format!("({column} = ANY (ARRAY[{}]))", values.join(", "))
                }
                _ => return None,
            };
            conditions.push(condition.clone());
            children.push(self.step(
                Operator::BitmapIndex {
                    name,
                    condition: Some(condition),
                },
                Source::ScanInput(owner, children.len()),
                vec![],
            ));
            Some(())
        };
        let intersection = match path {
            ScanAccess::BitmapProbes {
                intersection,
                paths,
            } => {
                for (oid, expr) in paths {
                    let key = expressions::term(access, expr, outer?, None, 0)?;
                    add(*oid, vec![key], Comparison::Eq)?;
                }
                *intersection
            }
            ScanAccess::BitmapOr(paths) => {
                for (oid, key) in paths {
                    let values = key
                        .bound
                        .iter()
                        .map(|v| Some(v.as_i64().ok()??.to_string()))
                        .collect::<Option<Vec<_>>>()?;
                    add(*oid, values, key.comparison)?;
                }
                false
            }
            _ => return None,
        };
        let separator = if intersection { " AND " } else { " OR " };
        let condition = Some(format!("({})", conditions.join(separator)));
        let child = self.step(
            Operator::BitmapCombine { intersection },
            Source::Probes(owner),
            children,
        );
        Some((
            Index {
                bitmap: true,
                condition,
                ..Index::default()
            },
            child,
        ))
    }
}
