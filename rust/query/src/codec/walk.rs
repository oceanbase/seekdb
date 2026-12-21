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

//! Walk every scope before storing or returning a definition. Unsupported
//! statement-only features fail the operation instead of losing semantics.
use super::*;
use ::sql_types::postgres::routines::ProcedureKind;
use ::sql_types::Oid as TypeOid;

impl<C: Catalog> Context<'_, C> {
    pub(super) fn query(&mut self, q: &mut Query<'_>) -> Result<(), Error<C::Error>> {
        if q.lock.is_some()
            || q.output_target.is_some()
            || !q.hints.items.is_empty()
            || q.hints.enable_hidden_rowid
            || !q.hints.name.is_empty()
            || q.options.calc_found_rows
        {
            return Err(Error::Unsupported);
        }
        if !valid_sources(&q.sources) {
            return Err(Error::InvalidDefinition);
        }
        self.levels.push(Scope {
            slots: Vec::with_capacity(q.relations.len()),
            targets: q.projection.len(),
            subqueries: q.subqueries.len(),
            cte_widths: Vec::new(),
        });
        // A non-recursive CTE can see earlier definitions, never itself.
        for cte in &mut q.common_tables {
            self.query(&mut cte.query)?;
            let width = cte.query.projection.len();
            if cte.columns.len() != width {
                return Err(Error::InvalidDefinition);
            }
            self.levels.last_mut().unwrap().cte_widths.push(width);
        }
        for entry in &mut q.relations {
            let slot = match entry {
                RangeTableEntry::Table(table) => {
                    self.table(table)?;
                    Slot::Base(table.id)
                }
                RangeTableEntry::Generator {
                    argument, function_source: true, ordinality, generated_id: None, ..
                } => self.function_source(argument, *ordinality)?,
                RangeTableEntry::Derived { query, .. } => Slot::Output(query.projection.len()),
                RangeTableEntry::Values { column_types, .. } => Slot::Output(column_types.len()),
                RangeTableEntry::CommonTable { reference, .. } => {
                    let width = self
                        .levels
                        .iter()
                        .rev()
                        .filter(|scope| !scope.cte_widths.is_empty())
                        .nth(reference.levels)
                        .and_then(|scope| scope.cte_widths.get(reference.index))
                        .ok_or(Error::InvalidDefinition)?;
                    Slot::Output(*width)
                }
                _ => return Err(Error::Unsupported),
            };
            self.levels.last_mut().unwrap().slots.push(slot);
        }
        for t in &mut q.projection {
            if t.parameter_template.is_some() {
                return Err(Error::Unsupported);
            }
            self.expr(&mut t.expression)?;
        }
        for col in &mut q.named_window_columns {
            self.column(col, 0)?;
        }
        for pred in q.filter.iter_mut().chain(&mut q.having) {
            self.predicate(pred)?;
        }
        for (_, node) in &mut q.sources.nodes {
            match node {
                Source::Join {
                    conditions, keys, ..
                } => {
                    for pred in conditions {
                        self.predicate(pred)?;
                    }
                    for col in keys.iter_mut().filter_map(|k| k.coalesced.as_mut()) {
                        self.column(&mut col.left, 0)?;
                        self.column(&mut col.right, 0)?;
                    }
                }
                Source::Table(index) if index.0 >= q.relations.len() => {
                    return Err(Error::InvalidDefinition)
                }
                Source::Table(_) => {}
            }
        }
        for key in q
            .order
            .iter_mut()
            .chain(q.grouping.iter_mut().flat_map(|g| &mut g.keys))
        {
            self.expr(&mut key.expression)?;
        }
        if let Some(limit) = &mut q.limit {
            if let Some(count) = &mut limit.count {
                self.expr(&mut count.expression)?;
            }
            if let Some(offset) = &mut limit.offset {
                self.expr(&mut offset.expression)?;
            }
        }
        for entry in &mut q.relations {
            match entry {
                RangeTableEntry::Table(_) | RangeTableEntry::CommonTable { .. }
                | RangeTableEntry::Generator { .. } => {}
                RangeTableEntry::Derived {
                    query,
                    snapshot: None,
                    hybrid_search: false,
                    ..
                } => self.query(query)?,
                RangeTableEntry::Values { cells, .. } => self.expressions(cells)?,
                _ => return Err(Error::Unsupported),
            }
        }
        for sub in &mut q.subqueries {
            self.query(sub)?;
        }
        if let Some(set) = &mut q.set {
            match &mut set.input {
                SetInput::Compound(branches) => {
                    for b in branches {
                        self.query(&mut b.query)?;
                    }
                }
                SetInput::Values { rows, .. } => self.expressions(rows)?,
                SetInput::Recursive(_) => return Err(Error::Unsupported),
            }
        }
        self.levels.pop();
        Ok(())
    }

    fn function_source(&mut self, argument: &mut Expr, ordinality: bool) -> Result<Slot, Error<C::Error>> {
        self.expr(argument)?;
        let ty = argument.sql_type().ok_or(Error::InvalidDefinition)?;
        if ty.is_composite() {
            let record = self.catalog.record_fields(ty.oid()).map_err(Error::Catalog)?;
            let mut fields = Vec::new();
            for (i, field) in record.slots.into_iter().enumerate() {
                if let Some(ty) = field {
                    fields.push((i16::try_from(i + 1).map_err(|_| Error::InvalidDefinition)?, ty));
                }
            }
            // Ordinality belongs to the scan, never to a composite attribute.
            if ordinality {
                fields.push((0, Oid::INT8.sql_type()));
            }
            return Ok(Slot::Composite { relation: record.relation, fields });
        }
        let width = argument.output_fields().len();
        if !argument.returns_set() && width == 0 {
            return Err(Error::Unsupported);
        }
        Ok(Slot::Output(width.max(1) + usize::from(ordinality)))
    }

    fn call(
        &self,
        procedure: ProcedureRef,
        arguments: &[Expr],
        result: Option<&SqlType>,
        kind: ProcedureKind,
    ) -> Result<(), Error<C::Error>> {
        let routine = self.catalog.resolve_procedure(procedure).map_err(Error::Catalog)?;
        let expected = if routine.result == TypeOid::ANYENUM {
            arguments.first().and_then(Expr::sql_type).filter(SqlType::is_named_enum)
                .map(|ty| ty.oid()).ok_or(Error::InvalidDefinition)?
        } else if routine.result == TypeOid::ANYARRAY {
            arguments.first().and_then(Expr::sql_type).and_then(|ty| ty.oid().array_type())
                .ok_or(Error::InvalidDefinition)?
        } else {
            routine.result
        };
        if routine.kind != kind
            || result.map(|ty| ty.oid()) != Some(expected)
            || !routine.accepts_arity(arguments.len())
            || arguments.iter().enumerate().any(|(index, arg)| {
                let ty = routine.argument_type(index);
                match ty {
                    TypeOid::ANY => false,
                    TypeOid::ANYENUM => arg.sql_type().is_none_or(|input| !input.is_named_enum() || input.oid() != expected),
                    TypeOid::ANYNONARRAY => arg.sql_type().is_none_or(|input| input.oid().category() == "A"),
                    _ => arg.sql_type().is_some_and(|input| input.base_type().oid() != ty),
                }
            })
        {
            return Err(Error::InvalidDefinition);
        }
        Ok(())
    }

    fn comparison(
        &self,
        operator: ComparisonOperator,
        left: &Expr,
        right: &[Expr],
    ) -> Result<(), Error<C::Error>> {
        self.subject_comparison(operator.into(), left, right)
    }

    fn subject_comparison(
        &self,
        comparison: crate::SubjectComparison,
        left: &Expr,
        right: &[Expr],
    ) -> Result<(), Error<C::Error>> {
        let ComparisonOperator::Catalog(procedure) = comparison.operator else {
            return Err(Error::Unsupported);
        };
        let routine = self.catalog.resolve_procedure(procedure).map_err(Error::Catalog)?;
        if routine.operator.is_none()
            || routine.comparison.is_none()
        {
            return Err(Error::InvalidDefinition);
        }
        let &[lhs, rhs] = routine.args else { return Err(Error::InvalidDefinition) };
        let valid_subject = if let Some(cast) = comparison.cast {
            self.catalog.check_cast(cast).map_err(Error::Catalog)?;
            cast.context == ::sql_types::postgres::routines::Coercion::Implicit
                && left.sql_type().is_some_and(|input| input.oid() == cast.source)
                && cast.target == lhs
        } else {
            left.accepts_comparison_type(lhs)
        };
        if right.is_empty() || !valid_subject
            || !right.iter().all(|value| value.accepts_comparison_type(rhs))
        {
            return Err(Error::InvalidDefinition);
        }
        Ok(())
    }

    fn predicate(&mut self, p: &mut Predicate) -> Result<(), Error<C::Error>> {
        match p {
            Predicate::Compare { operator, left, right, .. } => {
                match operator {
                    ComparisonOperator::Native(Comparison::NullSafeEq) if self.row_expression => {}
                    ComparisonOperator::Native(Comparison::Eq | Comparison::Ne)
                        if self.row_expression && left.sql_type().is_some_and(|ty| {
                            ty.is_composite() && right.sql_type().as_ref() == Some(&ty)
                        }) => {}
                    _ => self.comparison(*operator, left, std::slice::from_ref(right))?,
                }
            }
            Predicate::Between {
                subject,
                lower,
                upper,
                operators,
                ..
            } => {
                self.subject_comparison(operators[0], subject, std::slice::from_ref(lower))?;
                self.subject_comparison(operators[1], subject, std::slice::from_ref(upper))?;
            }
            Predicate::Membership {
                subject, values, operator, ..
            } => {
                self.comparison(*operator, subject, values)?;
            }
            Predicate::AutoIncrementNullTest { .. } => return Err(Error::Unsupported),
            Predicate::Truth(_) | Predicate::Not(_) | Predicate::NullTest { .. }
            | Predicate::Exists { .. } | Predicate::Logical { .. } | Predicate::Like(_) => {}
        }
        p.try_for_each_child_mut(|child| self.expr(child))
    }

    fn expressions(&mut self, values: &mut [Expr]) -> Result<(), Error<C::Error>> {
        values.iter_mut().try_for_each(|e| self.expr(e))
    }

    // Finish validating and remapping each call before descending. The
    // catalog lookup and record reconstruction frames must not accumulate
    // at every level of a deeply nested expression.
    fn call_operands<'e>(
        &mut self,
        function: &mut Function,
        sql: &mut Option<std::sync::Arc<SqlFunction>>,
        operands: &'e mut Box<[Expr]>,
        result: &SqlType,
    ) -> Result<&'e mut [Expr], Error<C::Error>> {
        match *function {
            Function::RegprocLiteral => {
                let [Expr::SignedInteger { value, .. }] = operands.as_ref() else {
                    return Err(Error::InvalidDefinition);
                };
                if result.builtin() != Some(sql_types::postgres::Oid::REGPROC) {
                    return Err(Error::InvalidDefinition);
                }
                let oid = Oid::try_from(*value).map_err(|_| Error::InvalidDefinition)?;
                if self.catalog.user_procedure(oid).map_err(Error::Catalog)? {
                    self.references.procedures.insert(oid);
                }
            }
            Function::RegclassLiteral => {
                let [Expr::SignedInteger { value, .. }] = operands.as_ref() else {
                    return Err(Error::InvalidDefinition);
                };
                if result.builtin() != Some(sql_types::postgres::Oid::REGCLASS) {
                    return Err(Error::InvalidDefinition);
                }
                let oid = Oid::try_from(*value).map_err(|_| Error::InvalidDefinition)?;
                // A numeric input can name an unassigned OID. Never
                // acquire a dependency if that OID is allocated later.
                if self.direction == Direction::Store &&
                    !self.catalog.relation_exists(oid).map_err(Error::Catalog)? {
                    *function = Function::Cast;
                } else {
                    self.references.relations.entry(oid).or_default();
                }
            }
            Function::Sql { oid, supplied, skipped } => {
                // Inline scalar programs must be closed. A stored SELECT
                // holds an OID and loads the callee's header, never its plan.
                if matches!(self.levels.first().and_then(|s| s.slots.first()), Some(Slot::Arguments(_))) {
                    return Err(Error::Unsupported);
                }
                // An explicit call in a default can name the same function.
                // Loading its defaults again would recurse through pg_proc.
                let explicit = (self.direction == Direction::Load && self.levels.is_empty() && skipped == 0)
                    .then_some(supplied);
                let def = self.catalog.sql_function(oid, explicit).map_err(Error::Catalog)?;
                // Binding may precede the catalog edit snapshot. Do not
                // serialize a different program from the one used to build
                // a physical key, even when both calls have the same OID.
                if self.direction == Direction::Store && sql.as_ref().is_some_and(|bound| bound != &def) {
                    return Err(Error::StaleDefinition);
                }
                let defaults = def.omitted_arguments(supplied).ok_or(Error::InvalidDefinition)?;
                let expected = match self.direction {
                    Direction::Store => def.args.len(),
                    Direction::Load => supplied,
                };
                if (def.returns_set && (self.row_expression || self.levels.is_empty()))
                    || def.result.oid() != result.oid()
                    || expected != operands.len()
                    || operands.iter().zip(&def.args).any(|(v, ty)| {
                        v.sql_type().is_some_and(|arg| arg.base_type().oid() != ty.oid())
                    })
                {
                    return Err(Error::InvalidDefinition);
                }
                // Persist only explicit arguments. A view must follow a
                // replacement's defaults and depend on the procedure itself.
                if !defaults.is_empty() && self.column_map.is_none() {
                    let mut args = std::mem::take(operands).into_vec();
                    match self.direction {
                        Direction::Store => args.truncate(supplied),
                        Direction::Load => args.extend_from_slice(defaults),
                    }
                    *operands = args.into();
                }
                // Keep a placeholder for each gap so later named arguments
                // retain their positions when a replacement changes defaults.
                if skipped != 0 {
                    if supplied < 128 && skipped >> supplied != 0 { return Err(Error::InvalidDefinition); }
                    for (index, operand) in operands[..supplied].iter_mut().enumerate() {
                        if index < 128 && skipped & (1u128 << index) != 0 {
                            let default = def.omitted_arguments(index).and_then(|d| d.first())
                                .ok_or(Error::InvalidDefinition)?;
                            if self.column_map.is_none() {
                                *operand = match self.direction {
                                    Direction::Store => Expr::Null,
                                    Direction::Load => default.clone(),
                                };
                            }
                        } else {
                            self.expr(operand)?;
                        }
                    }
                }
                *sql = Some(def);
                self.references.procedures.insert(oid);
                if skipped != 0 { return Ok(&mut []); }
                return Ok(&mut operands[..supplied]);
            }
            Function::Procedure(proc) => {
                let routine = self.catalog.resolve_procedure(proc).map_err(Error::Catalog)?;
                if routine.kind != ProcedureKind::Function {
                    return Err(Error::InvalidDefinition);
                }
                let mut array_type = None;
                use sql_types::postgres::Oid;
                let expected = if routine.result == Oid::ANYCOMPATIBLEARRAY {
                    result.oid().array_element().ok_or(Error::InvalidDefinition)?;
                    result.oid()
                } else {
                    routine.result
                };
                if !routine.accepts_arity(operands.len())
                    || expected != result.oid()
                    || operands.iter().enumerate().any(|(index, v)| {
                        let ty = &routine.argument_type(index);
                        let actual = || v.sql_type().and_then(|t| t.base_type().builtin());
                        if *ty == Oid::ANY {
                            return false;
                        }
                        if *ty == Oid::ANYCOMPATIBLEARRAY {
                            return actual() != Some(expected);
                        }
                        if *ty == Oid::ANYCOMPATIBLE {
                            return actual() != expected.array_element();
                        }
                        if *ty == sql_types::postgres::Oid::ANYNONARRAY {
                            // The binder inserts a text assignment cast on the
                            // polymorphic side of textanycat and anytextcat.
                            return routine.implementation != sql_types::postgres::routines::Implementation::ConcatWithCast
                                || v.sql_type().and_then(|t| t.builtin()) != Some(sql_types::postgres::Oid::TEXT);
                        }
                        if *ty == sql_types::postgres::Oid::ANYELEMENT {
                            return v.try_return_type().is_none();
                        }
                        if *ty == sql_types::postgres::Oid::ANYARRAY {
                            let Some(actual) = v.try_return_type().and_then(|t| t.builtin()) else {
                                return true;
                            };
                            return actual.category() != "A"
                                || array_type.replace(actual).is_some_and(|t| t != actual);
                        }
                        v.sql_type().is_some_and(|arg| arg.base_type().oid() != *ty)
                    })
                {
                    return Err(Error::InvalidDefinition);
                }
            }
            Function::WholeRow(relation) if !self.row_expression => {
                // Persist the range-table identity, not a snapshot of the
                // attributes. The row type is the stable dependency even
                // after CREATE OR REPLACE VIEW adds output columns.
                let Some(Slot::Base(oid)) = self.scope(0)?.slots.get(relation.0) else {
                    return Err(Error::InvalidDefinition);
                };
                let source = &self.relations[oid];
                if source.row_type != result.oid() {
                    return Err(Error::InvalidDefinition);
                }
                *operands = match self.direction {
                    Direction::Store => Box::default(),
                    Direction::Load if operands.is_empty() => source.attributes.range(1..)
                        .map(|(_, (id, ty))| Ok(Expr::Column(ColumnRef::Column(Var {
                            relation,
                            identity: ColumnIdentity::Catalog(*id),
                            column_type: sql_types::ColumnDesc::new(ty.clone(), true),
                            width: catalog_types::ColumnWidth::Default,
                            generated: false,
                        }))))
                        .collect::<Result<_, _>>()?,
                    Direction::Load => return Err(Error::InvalidDefinition),
                };
                self.references.row_types.insert(result.oid());
                return Ok(&mut []);
            }
            Function::Record | Function::RecordLiteral | Function::WholeRow(_) => {
                if result.builtin().is_some() {
                    return Err(Error::Unsupported);
                }
                let fields = self.catalog.record_fields(result.oid()).map_err(Error::Catalog)?.slots;
                self.references.row_types.insert(result.oid());
                // Persist positional holes so a dropped attribute never shifts the
                // values of its neighbours. Missing trailing fields predate ADD.
                let mut original = std::mem::take(operands).into_vec().into_iter();
                let mut mapped = Vec::with_capacity(fields.len());
                for ty in fields {
                    let value = match (self.direction, &ty) {
                        (Direction::Store, None) => Expr::Null,
                        (Direction::Store, Some(_)) => original.next().ok_or(Error::InvalidDefinition)?,
                        (Direction::Load, None) => { original.next(); continue; }
                        (Direction::Load, Some(_)) => original.next().unwrap_or(Expr::Null),
                    };
                    let mut value = value;
                    if let (Some(expected), Some(actual)) = (ty, value.sql_type()) {
                        if expected != actual && self.direction == Direction::Load
                            && matches!(self.levels.first().and_then(|s| s.slots.first()), Some(Slot::Arguments(_)))
                        {
                            // A routine can construct a row from arguments of
                            // its original declaration after the target changes.
                            if *function == Function::RecordLiteral {
                                // Reparse an unknown text field as its new type.
                                // Casting through the old type would, for example,
                                // round a fractional numeric instead of rejecting it.
                                let Expr::Call { function: Function::Cast, return_type, operands, .. } = &mut value
                                    else { return Err(Error::InvalidDefinition) };
                                if expected.builtin().is_none() ||
                                    !matches!(operands.as_ref(), [Expr::Literal(_) | Expr::Null])
                                {
                                    return Err(Error::InvalidDefinition);
                                }
                                *return_type = expected;
                            } else {
                                self.adapt_record_value(&mut value, &actual, expected)?;
                            }
                        } else if expected.oid() != actual.oid() {
                            return Err(Error::InvalidDefinition);
                        }
                    }
                    mapped.push(value);
                }
                if original.next().is_some() { return Err(Error::InvalidDefinition); }
                *operands = mapped.into();
            }
            Function::RecordInput(oid) => {
                let [input] = operands.as_ref() else { return Err(Error::InvalidDefinition) };
                if result.oid() != oid || !matches!(input.sql_type().and_then(|ty| ty.builtin()),
                    Some(Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR)) {
                    return Err(Error::InvalidDefinition);
                }
                self.catalog.record_fields(oid).map_err(Error::Catalog)?;
                self.references.row_types.insert(oid);
            }
            // Standalone stored row programs have no session snapshot.
            Function::DomainCast(_) if self.row_expression => return Err(Error::Unsupported),
            Function::DomainCast(oid) => {
                let [input] = operands.as_ref() else { return Err(Error::InvalidDefinition) };
                if self.catalog.domain_type(oid).map_err(Error::Catalog)?.as_ref() != Some(result)
                    || input.sql_type().as_ref() != Some(result.base_type())
                {
                    return Err(Error::InvalidDefinition);
                }
                self.references.row_types.insert(oid);
            }
            Function::EnumCast(oid) => {
                if result.oid() != oid || operands.len() != 1 {
                    return Err(Error::InvalidDefinition);
                }
                self.references.row_types.insert(oid);
            }
            Function::Cast | Function::AssignmentCast if operands.len() != 1 => {
                return Err(Error::InvalidDefinition)
            }
            Function::ArrayConstructor => {
                let element = if let Some(element) = result.record_element() {
                    if self.catalog.record_array_oid(element).map_err(Error::Catalog)? != Some(result.oid()) {
                        return Err(Error::InvalidDefinition);
                    }
                    self.references.row_types.insert(element);
                    element
                } else {
                    result.oid().array_element().ok_or(Error::InvalidDefinition)?
                };
                if operands.iter().any(|v| v.sql_type().map(|ty| ty.oid()) != Some(element)) {
                    return Err(Error::InvalidDefinition);
                }
            }
            Function::ArrayComparison { procedure, .. } => {
                let proc = self.catalog.resolve_procedure(procedure).map_err(Error::Catalog)?;
                let [input, array] = operands.as_ref() else { return Err(Error::InvalidDefinition) };
                if input.sql_type().map(|ty| ty.base_type().oid()) != proc.args.first().copied()
                    || result.oid() != Oid::BOOL || procedure.operator.is_none()
                    || array.sql_type().map(|ty| ty.oid()) != Some(Oid::TEXT_ARRAY)
                    || !matches!(Function::Procedure(procedure).implementation(),
                        Some(sql_types::postgres::routines::Implementation::Regex { .. }))
                {
                    return Err(Error::InvalidDefinition);
                }
            }
            Function::ArrayElement | Function::ArrayMember => {
                let [array, _] = operands.as_ref() else { return Err(Error::InvalidDefinition) };
                let element = array.sql_type().and_then(|t| t.oid().array_element())
                    .ok_or(Error::InvalidDefinition)?;
                if result.oid() != if matches!(function, Function::ArrayElement) { element } else { Oid::BOOL } {
                    return Err(Error::InvalidDefinition);
                }
            }
            Function::MinMax { .. } if operands.is_empty() || operands.iter().any(|v| {
                v.sql_type().map(|ty| ty.oid()) != Some(result.oid())
            }) => return Err(Error::InvalidDefinition),
            Function::CatalogCast { cast, .. } => {
                if operands.len() != 1
                    || operands[0].sql_type().map(|ty| ty.base_type().oid()) != Some(cast.source)
                    || result.oid() != cast.target
                {
                    return Err(Error::InvalidDefinition);
                }
                self.catalog.check_cast(cast).map_err(Error::Catalog)?;
            }
            Function::NullIf(operator) => {
                let [left, right] = operands.as_ref() else {
                    return Err(Error::InvalidDefinition);
                };
                self.comparison(operator, left, std::slice::from_ref(right))?;
                if left.sql_type().as_ref() != Some(result) {
                    return Err(Error::InvalidDefinition);
                }
            }
            _ => {}
        }
        Ok(operands)
    }

    // Recheck the same cast during ALTER and when loading the original
    // definition after restart. Keep the stored program and its OIDs intact.
    fn adapt_record_value(
        &self, value: &mut Expr, from: &SqlType, to: SqlType,
    ) -> Result<(), Error<C::Error>> {
        if !self.catalog.record_assignment(from, &to).map_err(Error::Catalog)? {
            return Err(Error::InvalidDefinition);
        }
        let inner = std::mem::replace(value, Expr::Null);
        let function = if matches!(inner, Expr::Call { function: Function::Field(_), .. }) {
            Function::Cast
        } else {
            Function::AssignmentCast
        };
        *value = Expr::Call {
            function, sql: None, operands: Box::new([inner]),
            return_type: to, nullable: true,
        };
        Ok(())
    }

    pub(super) fn expr(&mut self, expr: &mut Expr) -> Result<(), Error<C::Error>> {
        self.visit_expr(expr, true)
    }

    pub(super) fn visit_expr(
        &mut self, expr: &mut Expr, preserve_result: bool,
    ) -> Result<(), Error<C::Error>> {
        if self.row_expression
            && matches!(
                expr,
                Expr::Window(_) | Expr::Aggregate(_) | Expr::Subquery { .. }
            )
        {
            return Err(Error::Unsupported);
        }
        if self.row_expression
            && matches!(expr, Expr::Call { function, .. } if matches!(function.implementation(), Some(sql_types::postgres::routines::Implementation::ViewDefinition)))
        {
            return Err(Error::Unsupported);
        }
        match expr {
            // A default is evaluated by the writer with transaction time.
            // Index and CHECK programs do not carry an execution clock.
            Expr::Parameter(BoundParameter::Prepare { index, sql_type: Some(ty) })
                if self.routine_args.and_then(|args| args.get(*index)) == Some(ty) => return Ok(()),
            Expr::StatementTimestamp { .. } if self.row_expression && self.levels.is_empty() => return Ok(()),
            Expr::Column(c) => return self.column(c, 0),
            Expr::OuterColumn { levels, value } if *levels > 0 => return self.column(value, *levels),
            Expr::Call { function: Function::Field(slot), operands, return_type, .. } => {
                let [value] = operands.as_mut() else { return Err(Error::InvalidDefinition) };
                let ty = value.try_return_type().ok_or(Error::InvalidDefinition)?;
                let record = self.catalog.record_fields(ty.oid()).map_err(Error::Catalog)?;
                // A runtime record is dense. Persist the original attribute
                // number so dropping an earlier field cannot change the target.
                let mut live = record.slots.iter().enumerate()
                    .filter_map(|(i, ty)| ty.as_ref().map(|ty| (i + 1, ty))).enumerate();
                let (index, (number, field)) = match self.direction {
                    Direction::Store => live.nth(*slot),
                    Direction::Load => live.find(|(_, (number, _))| *number == *slot),
                }.ok_or(Error::InvalidDefinition)?;
                if self.direction == Direction::Store && field != return_type {
                    return Err(Error::StaleDefinition);
                }
                self.references.relations.entry(record.relation).or_default()
                    .insert(number.try_into().map_err(|_| Error::InvalidDefinition)?);
                if self.column_map.is_none() {
                    *slot = match self.direction {
                        Direction::Store => number,
                        Direction::Load => index,
                    };
                }
                self.expr(value)?;
                // Preserve the bound consumer's input type after a field change.
                if field != return_type {
                    let prior = std::mem::replace(return_type, field.clone());
                    if preserve_result {
                        self.adapt_record_value(expr, field, prior)?;
                    }
                }
                return Ok(());
            }
            Expr::Call {
                function,
                sql,
                operands,
                return_type,
                ..
            } => {
                let children = self.call_operands(function, sql, operands, return_type)?;
                return self.expressions(children);
            }
            Expr::Collate { value, target } => {
                self.expr(value)?;
                let source = value.sql_type().ok_or(Error::InvalidDefinition)?;
                return self.catalog.check_collation(&source, target).map_err(Error::Catalog);
            }
            Expr::Predicate(p) => return self.predicate(p),
            Expr::Aggregate(a) => {
                self.call(a.function, &a.arguments, a.return_type.as_ref(), ProcedureKind::Aggregate)?;
            }
            Expr::Window(w) => {
                self.call(w.function, &w.arguments, w.return_type.as_ref(), ProcedureKind::Window)?;
            }
            Expr::Case(case) => {
                if case.arms.is_empty() {
                    return Err(Error::InvalidDefinition);
                }
                if let Some(operand) = &case.operand {
                    if case.comparisons.len() != case.arms.len() {
                        return Err(Error::InvalidDefinition);
                    }
                    for (operator, [condition, _]) in case.comparisons.iter().zip(&case.arms) {
                        self.subject_comparison(*operator, operand, std::slice::from_ref(condition))?;
                    }
                } else if !case.comparisons.is_empty() {
                    return Err(Error::InvalidDefinition);
                }
            }
            Expr::Row(_) | Expr::Coalesce { .. }
            | Expr::Quantified { .. } | Expr::ConvertCharset { .. } => {}
            Expr::Null
            | Expr::Boolean(_)
            | Expr::Literal(_)
            | Expr::SignedInteger { .. }
            | Expr::UnsignedInteger { .. } => {}
            Expr::OutputRef { index, .. } if index.0 < self.scope(0)?.targets => {}
            Expr::OuterOutput { index, levels, .. }
                if *levels > 0 && index.0 < self.scope(*levels)?.targets => {}
            Expr::Subquery { index, .. } if *index < self.scope(0)?.subqueries => {}
            Expr::OutputRef { .. }
            | Expr::OuterOutput { .. }
            | Expr::Subquery { .. }
            | Expr::OuterColumn { .. } => return Err(Error::InvalidDefinition),
            _ => return Err(Error::Unsupported),
        }
        expr.try_for_each_child_mut(|child| self.expr(child))
    }
}

/// The FROM tree is stored as a flat list. Consume each node exactly once
/// to catch duplicate IDs, cycles, dangling children and unreachable nodes.
fn valid_sources(sources: &Sources<Predicate>) -> bool {
    let mut nodes: BTreeMap<_, _> = sources
        .nodes
        .iter()
        .map(|(id, node)| (id.0, node))
        .collect();
    if nodes.len() != sources.nodes.len() {
        return false;
    }
    let mut todo = sources.roots.clone();
    while let Some(id) = todo.pop() {
        match nodes.remove(&id.0) {
            Some(Source::Join { left, right, .. }) => todo.extend([*left, *right]),
            Some(Source::Table(_)) => {}
            None => return false,
        }
    }
    nodes.is_empty()
}
