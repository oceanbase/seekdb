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
    fn refresh_enum_result(&self, ty: &mut SqlType) -> Result<(), Error<C::Error>> {
        if self.direction != Direction::Load { return Ok(()); }
        if let Some(fields) = ty.record_fields() {
            if fields.iter().any(|(_, field)| field.base_type().is_named_enum() || field.base_type().enum_element().is_some()) {
                let mut updated = fields.to_vec();
                for (_, field) in &mut updated {
                    self.refresh_enum_type(field)?;
                }
                *ty = SqlType::anonymous_record(updated).ok_or(Error::InvalidDefinition)?;
            }
            return Ok(());
        }
        self.refresh_enum_type(ty)
    }

    fn refresh_enum_type(&self, ty: &mut SqlType) -> Result<(), Error<C::Error>> {
        if ty.is_domain() && ty.base_type().enum_element().is_some() {
            let current = self.catalog.domain_type(ty.oid()).map_err(Error::Catalog)?
                .ok_or(Error::InvalidDefinition)?;
            self.column_type(ty, &current)?;
        } else if ty.base_type().is_named_enum() {
            let current = self.catalog.enum_type(ty.oid()).map_err(Error::Catalog)?;
            if !current.base_type().is_named_enum() || current.oid() != ty.oid()
                || current.base_type().oid() != ty.base_type().oid() {
                return Err(Error::InvalidDefinition);
            }
            *ty = current;
        } else if let Some(element) = ty.enum_element() {
            if self.catalog.record_array_oid(element.oid()).map_err(Error::Catalog)? != Some(ty.oid()) {
                return Err(Error::InvalidDefinition);
            }
            let current = self.catalog.enum_type(element.oid()).map_err(Error::Catalog)?;
            *ty = SqlType::enum_array(ty.oid(), current).ok_or(Error::InvalidDefinition)?;
        }
        Ok(())
    }

    fn range_member(&mut self, argument: &mut Expr) -> Result<(), Error<C::Error>> {
        if let Expr::Call { function: function @ (Function::Sql { .. } | Function::UnnestArrays), sql, operands, return_type, .. } = argument {
            let children = self.call_operands(function, sql, operands, return_type, true)?;
            self.expressions(children)?;
        } else {
            self.expr(argument)?;
        }
        Ok(())
    }

    fn rows_from(
        &mut self,
        members: &mut [Expr],
        columns: &mut Vec<Vec<u8>>,
        origins: &mut Vec<(usize, i16)>,
        ordinality: bool,
    ) -> Result<Slot, Error<C::Error>> {
        let mut layout = BTreeMap::new();
        let mut names = Vec::new();
        for (index, member) in members.iter_mut().enumerate() {
            self.range_member(member)?;
            let fields = member.output_fields();
            let ty = member.sql_type().ok_or(Error::InvalidDefinition)?;
            let record = if ty.is_composite() && !fields.is_empty() {
                Some(
                    self.catalog
                        .record_fields(ty.oid())
                        .map_err(Error::Catalog)?,
                )
            } else {
                None
            };
            let slots = match &record {
                Some(record) => record
                    .slots
                    .iter()
                    .map(|field| field.as_ref().map(SqlType::oid))
                    .collect(),
                None if fields.is_empty() => vec![Some(ty.oid())],
                None => fields.iter().map(|(_, oid)| Some(*oid)).collect(),
            };
            let mut fields = fields.into_iter();
            for (offset, oid) in slots.into_iter().enumerate() {
                let attribute = i16::try_from(offset + 1).map_err(|_| Error::InvalidDefinition)?;
                let output = if let Some(oid) = oid {
                    let name = match fields.next() {
                        Some((name, actual)) if oid == actual => name.as_bytes(),
                        Some(_) => return Err(Error::StaleDefinition),
                        None if record.is_none() => b"".as_slice(),
                        None => return Err(Error::StaleDefinition),
                    };
                    names.push(name.to_vec());
                    Some(names.len() - 1)
                } else {
                    None
                };
                layout.insert(
                    (index, attribute),
                    RangeColumn {
                        index: output,
                        attribute,
                        relation: record.as_ref().map(|r| r.relation),
                        ty: oid,
                    },
                );
            }
            if fields.next().is_some() {
                return Err(Error::StaleDefinition);
            }
        }
        if ordinality {
            layout.insert(
                (members.len(), 1),
                RangeColumn {
                    index: Some(names.len()),
                    attribute: 1,
                    relation: None,
                    ty: Some(TypeOid::INT8),
                },
            );
            names.push(b"ordinality".to_vec());
        }
        if self.direction == Direction::Store {
            *origins = layout
                .iter()
                .filter_map(|(key, field)| field.index.map(|_| *key))
                .collect();
        }
        if origins.len() != columns.len() || columns.iter().any(Vec::is_empty) {
            return Err(Error::InvalidDefinition);
        }
        let mut slots = Vec::with_capacity(origins.len());
        for (key, alias) in origins.iter().zip(columns.drain(..)) {
            let field = layout.remove(key).ok_or(Error::InvalidDefinition)?;
            if let Some(index) = field.index {
                names[index] = alias;
            }
            slots.push(field);
        }
        *columns = names;
        Ok(Slot::RowsFrom(slots))
    }

    fn function_source(
        &mut self,
        argument: &mut Expr,
        columns: &mut Vec<Vec<u8>>,
        origins: &mut Vec<(usize, i16)>,
        ordinality: bool,
    ) -> Result<Slot, Error<C::Error>> {
        if let Expr::Row(members) = argument {
            return self.rows_from(members, columns, origins, ordinality);
        }
        self.range_member(argument)?;
        let fields = argument.output_fields();
        let width = fields.len().max(1) + usize::from(ordinality);
        if let Some(ty) = argument.sql_type().filter(|ty| ty.is_composite() && !fields.is_empty()) {
            let ordinal_name = if ordinality {
                Some(
                    columns
                        .pop()
                        .filter(|name| !name.is_empty())
                        .ok_or(Error::InvalidDefinition)?,
                )
            } else {
                None
            };
            let record = self.catalog.record_fields(ty.oid()).map_err(Error::Catalog)?;
            if record.slots.iter().flatten().map(SqlType::oid).ne(fields.iter().map(|f| f.1)) {
                return Err(Error::StaleDefinition);
            }
            // Keep aliases indexed by attnum on disk, even across holes.
            let mut aliases = std::mem::take(columns).into_iter();
            match self.direction {
                Direction::Store => {
                    if aliases.len() != fields.len() || aliases.as_slice().iter().any(Vec::is_empty)
                    {
                        return Err(Error::InvalidDefinition);
                    }
                    columns.extend(record.slots.iter().map(|ty|
                        if ty.is_some() { aliases.next().unwrap() } else { Vec::new() }));
                }
                Direction::Load => {
                    let mut names = fields.iter();
                    for slot in &record.slots {
                        let alias = aliases.next();
                        if slot.is_some() {
                            let name = names.next().ok_or(Error::InvalidDefinition)?.0;
                            columns.push(alias.filter(|v| !v.is_empty()).unwrap_or_else(|| name.as_bytes().to_vec()));
                        }
                    }
                }
            }
            columns.extend(ordinal_name);
            return Ok(Slot::Function(record, ordinality));
        }
        if columns.len() != width || columns.iter().any(Vec::is_empty) {
            return Err(Error::InvalidDefinition);
        }
        Ok(Slot::Output(width))
    }

    pub(super) fn query(&mut self, q: &mut Query<'_>) -> Result<(), Error<C::Error>> {
        self.query_block(q, None)
    }

    fn query_block(&mut self, q: &mut Query<'_>, working: Option<usize>) -> Result<(), Error<C::Error>> {
        // Store row marks by range-table index, never by a displayed
        // alias which can change during view expansion or deparsing.
        if q.lock.is_none() && !q.lock_targets.is_empty()
            || q.lock_targets.iter().any(|i| i.0 >= q.relations.len()) {
            return Err(Error::InvalidDefinition);
        }
        if matches!(q.lock, Some(crate::QueryLock::DurationOverflow | crate::QueryLock::InvalidFraction))
            || matches!(q.lock, Some(crate::QueryLock::WaitMicros(n)) if n != 0)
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
        // Inspect the stored attribute numbers before resolving live IDs.
        if self.direction == Direction::Load {
            self.grouping_dependencies(q)?;
        }
        self.levels.push(Scope {
            slots: Vec::with_capacity(q.relations.len()),
            targets: q.projection.len(),
            subqueries: q.subqueries.iter().map(|child| child.projection.iter()
                .map(|t| t.sql_type.clone()).collect()).collect(),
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
        let mut working = working;
        for entry in &mut q.relations {
            let slot = match entry {
                RangeTableEntry::WorkingTable { .. } =>
                    Slot::Output(working.take().ok_or(Error::InvalidDefinition)?),
                RangeTableEntry::Table(table) => {
                    self.table(table)?;
                    Slot::Base(table.id)
                }
                RangeTableEntry::Derived { query, .. } => Slot::Output(query.projection.len()),
                RangeTableEntry::Values { column_types, .. } => Slot::Output(column_types.len()),
                RangeTableEntry::Generator {
                    argument,
                    columns,
                    origins,
                    ordinality,
                    function_source: true,
                    ..
                } => self.function_source(argument, columns, origins, *ordinality)?,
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
        if working.is_some() { return Err(Error::InvalidDefinition); }
        for t in &mut q.projection {
            if t.parameter_template.is_some() {
                return Err(Error::Unsupported);
            }
            self.expr(&mut t.expression)?;
            if let Some(ty) = &mut t.sql_type {
                self.refresh_enum_result(ty)?;
            }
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
                RangeTableEntry::Table(_) | RangeTableEntry::CommonTable { .. } | RangeTableEntry::WorkingTable { .. } => {}
                RangeTableEntry::Derived {
                    query,
                    snapshot: None,
                    hybrid_search: false,
                    ..
                } => self.query(query)?,
                RangeTableEntry::Values { cells, .. } => self.expressions(cells)?,
                RangeTableEntry::Generator { function_source: true, .. } => {}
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
                SetInput::Recursive(branches, traversal) => {
                    let [anchor, step] = branches.as_mut();
                    let width = anchor.projection.len();
                    if let Some(spec) = traversal {
                        let valid = |keys: &[usize]| !keys.is_empty() && keys.iter().all(|&i| i < width);
                        if spec.width() == 0 || spec.search.as_ref().is_some_and(|(keys, _)| !valid(keys)) {
                            return Err(Error::InvalidDefinition);
                        }
                        if let Some((keys, flags)) = &mut spec.cycle {
                            if !valid(keys) || !flags.iter().all(|e| matches!(e, Expr::Boolean(_) | Expr::Literal(_))) {
                                return Err(Error::InvalidDefinition);
                            }
                            self.expressions(flags)?;
                        }
                    }
                    let extra = traversal.as_ref().map_or(0, |t| t.width());
                    if width + extra != q.projection.len() || step.projection.len() != width {
                        return Err(Error::InvalidDefinition);
                    }
                    self.query(anchor)?;
                    self.query_block(step, Some(width))?;
                }
            }
        }
        if self.direction == Direction::Store {
            if let Some(group) = &q.grouping {
                self.references.constraints.extend(group.dependencies.iter().map(|(_, oid)| *oid));
            }
        }
        self.levels.pop();
        Ok(())
    }

    fn grouping_dependencies(&mut self, q: &Query<'_>) -> Result<(), Error<C::Error>> {
        let Some(group) = &q.grouping else { return Ok(()) };
        for &(id, constraint) in &group.dependencies {
            let Some(RangeTableEntry::Table(table)) = q.relations.get(id.0) else {
                return Err(Error::InvalidDefinition);
            };
            let keys = group.keys.iter().enumerate().filter_map(|(i, key)| {
                let value = match &key.expression {
                    Expr::OutputRef { index, .. } => &q.projection.get(index.0)?.expression,
                    expr => expr,
                };
                let Expr::Column(ColumnRef::Column(var)) = value else { return None };
                if var.relation != id || !group.sets.iter().all(|set| set.contains(&i)) {
                    return None;
                }
                match var.identity {
                    ColumnIdentity::Attribute(number) => Some(number),
                    _ => None,
                }
            }).collect::<Vec<_>>();
            if self.catalog.grouping_constraint(table.id, &keys).map_err(Error::Catalog)? != Some(constraint) {
                return Err(Error::InvalidDefinition);
            }
            self.references.constraints.insert(constraint);
        }
        Ok(())
    }

    fn ordered_call(
        &mut self, procedure: ProcedureRef, a: &crate::Aggregate,
        kind: ::sql_types::postgres::builtins::procedure::OrderedSet,
    ) -> Result<(), Error<C::Error>> {
        let routine = self.catalog.resolve_procedure(procedure).map_err(Error::Catalog)?;
        if a.distinct || a.order.is_empty() || routine.kind != ProcedureKind::Aggregate {
            return Err(Error::InvalidDefinition);
        }
        let expected = if kind.hypothetical() {
            if a.arguments.len() != a.order.len() || a.arguments.iter().zip(&a.order).any(|(arg, key)| {
                let Some(t) = arg.sql_type() else { return true };
                key.expression.sql_type().is_none_or(|k| k.oid() != t.oid())
            }) {
                return Err(Error::InvalidDefinition);
            }
            routine.result
        } else {
            let (sorted, direct) = routine.args.split_last().ok_or(Error::InvalidDefinition)?;
            let element = a.order[0].expression.sql_type().ok_or(Error::InvalidDefinition)?.oid();
            if a.order.len() != 1 || (*sorted != TypeOid::ANYELEMENT && *sorted != element)
                || direct.len() != a.arguments.len() || direct.iter().zip(&a.arguments).any(|(ty, arg)| {
                    arg.sql_type().is_none_or(|input| input.oid() != *ty)
                })
            {
                return Err(Error::InvalidDefinition);
            }
            match routine.result {
                TypeOid::ANYELEMENT => element,
                TypeOid::ANYARRAY => element.array_type().ok_or(Error::InvalidDefinition)?,
                other => other,
            }
        };
        if a.return_type.as_ref().map(SqlType::oid) != Some(expected) {
            return Err(Error::InvalidDefinition);
        }
        Ok(())
    }

    fn call(
        &mut self,
        procedure: ProcedureRef,
        arguments: &[Expr],
        result: Option<&SqlType>,
        kind: ProcedureKind,
    ) -> Result<(), Error<C::Error>> {
        // Stored aggregates, including window invocations, retain the
        // pg_proc identity. Only builtins have static Routine signatures.
        if procedure.oid >= TypeOid::FIRST_USER {
            if kind != ProcedureKind::Aggregate { return Err(Error::InvalidDefinition); }
            let Candidate::Aggregate { function, inputs, result: declared, .. } =
                self.catalog.aggregate_candidate(procedure.oid).map_err(Error::Catalog)?
            else { return Err(Error::InvalidDefinition) };
            if function != procedure || inputs.len() != arguments.len() {
                return Err(Error::InvalidDefinition);
            }
            let mut expected = declared.oid();
            for (input, arg) in inputs.iter().zip(arguments) {
                if input.oid() == TypeOid::ANY { continue; }
                let actual = arg.sql_type().ok_or(Error::InvalidDefinition)?.oid();
                match input.oid() {
                    TypeOid::ANYELEMENT | TypeOid::ANYARRAY | TypeOid::ANYCOMPATIBLE | TypeOid::ANYCOMPATIBLEARRAY => {
                        if matches!(input.oid(), TypeOid::ANYARRAY | TypeOid::ANYCOMPATIBLEARRAY) && !actual.is_true_array() {
                            return Err(Error::InvalidDefinition);
                        }
                        if matches!(input.oid(), TypeOid::ANYARRAY | TypeOid::ANYCOMPATIBLEARRAY)
                            && input.oid().variadic_element() == Some(expected) {
                            expected = actual.array_element().ok_or(Error::InvalidDefinition)?;
                        } else if expected == input.oid() { expected = actual; }
                        else if declared.oid() == input.oid() && expected != actual {
                            return Err(Error::InvalidDefinition);
                        }
                    }
                    oid if oid != actual => return Err(Error::InvalidDefinition),
                    _ => {}
                }
            }
            if result.map(SqlType::oid) != Some(expected) { return Err(Error::InvalidDefinition); }
            self.references.procedures.insert(procedure.oid);
            return Ok(());
        }
        let routine = self.catalog.resolve_procedure(procedure).map_err(Error::Catalog)?;
        let enum_type = routine.args.iter().zip(arguments)
            .find(|(ty, _)| **ty == TypeOid::ANYENUM)
            .and_then(|(_, arg)| arg.sql_type()).filter(SqlType::is_named_enum)
            .map(|ty| ty.oid());
        let expected = if routine.result == TypeOid::ANYENUM {
            arguments.first().and_then(Expr::sql_type).filter(SqlType::is_named_enum)
                .map(|ty| ty.oid()).ok_or(Error::InvalidDefinition)?
        } else if routine.result == TypeOid::ANYELEMENT {
            arguments.first().and_then(Expr::sql_type).map(|ty| ty.oid())
                .ok_or(Error::InvalidDefinition)?
        } else if routine.result == TypeOid::ANYARRAY && enum_type.is_some() {
            self.catalog.record_array_oid(enum_type.ok_or(Error::InvalidDefinition)?)
                .map_err(Error::Catalog)?.ok_or(Error::InvalidDefinition)?
        } else if routine.result == TypeOid::ANYARRAY && routine.args == [TypeOid::ANYARRAY] {
            arguments.first().and_then(Expr::sql_type).map(|ty| ty.base_type().oid())
                .filter(|ty| ty.is_true_array()).ok_or(Error::InvalidDefinition)?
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
                    // json_agg(anyelement) and its variants always return json or jsonb.
                    // The input element type is independent of that fixed result.
                    TypeOid::ANYELEMENT if sql_types::postgres::builtins::procedure::json_aggregate(procedure.oid).is_some() =>
                        arg.sql_type().is_none(),
                    TypeOid::ANYELEMENT => arg.sql_type().is_none_or(|ty| ty.oid() != expected),
                    TypeOid::ANYENUM => arg.sql_type().is_none_or(|input| !input.is_named_enum() || Some(input.oid()) != enum_type),
                    TypeOid::ANYARRAY => arg.sql_type().is_none_or(|input| input.base_type().oid() != expected),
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
        if lhs == rhs && (lhs == TypeOid::ANYENUM
            || (lhs == TypeOid::ANYARRAY && left.try_return_type().is_some_and(|ty| ty.enum_element().is_some())))
        {
            let ty = left.sql_type().ok_or(Error::InvalidDefinition)?;
            return if (lhs != TypeOid::ANYENUM || ty.is_named_enum()) && comparison.cast.is_none()
                && !right.is_empty() && right.iter().all(|value| value.sql_type().as_ref() == Some(&ty))
            {
                Ok(())
            } else {
                Err(Error::InvalidDefinition)
            };
        }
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
        if !p.valid_condition_inputs() {
            return Err(Error::InvalidDefinition);
        }
        match p {
            Predicate::Compare { operator, left, right, .. } => {
                match operator {
                    ComparisonOperator::Catalog(procedure) if matches!(left, Expr::Row(_))
                        && matches!(right, Expr::Quantified { .. }) => {
                        let Expr::Row(fields) = left else { unreachable!() };
                        let Expr::Quantified { query, .. } = right else { unreachable!() };
                        let Expr::Subquery { index, width, .. } = query.as_ref() else {
                            return Err(Error::InvalidDefinition);
                        };
                        let outputs = self.scope(0)?.subqueries.get(*index).ok_or(Error::InvalidDefinition)?;
                        let routine = self.catalog.resolve_procedure(*procedure).map_err(Error::Catalog)?;
                        let &[lhs, rhs] = routine.args else { return Err(Error::InvalidDefinition) };
                        if fields.len() != *width || outputs.len() != *width || routine.comparison.is_none()
                            || fields.iter().any(|arg| !arg.accepts_comparison_type(lhs))
                            || outputs.iter().any(|ty| ty.as_ref().map(|t| t.oid()) != Some(rhs))
                        {
                            return Err(Error::InvalidDefinition);
                        }
                    }
                    ComparisonOperator::BooleanTest if matches!(right, Expr::Boolean(_))
                        && left.try_return_type().is_some_and(|ty| ty.base_type().oid() == TypeOid::BOOL) => {}
                    ComparisonOperator::Native(Comparison::NullSafeEq)
                        if self.row_expression || (matches!(right, Expr::Boolean(_))
                            && left.try_return_type().is_some_and(|ty| ty.base_type().oid() == TypeOid::BOOL)) => {}
                    ComparisonOperator::Native(Comparison::NullSafeEq)
                        if left.try_return_type().zip(right.try_return_type()).is_some_and(|(a, b)|
                            (a.base_type().is_named_enum() || a.base_type().enum_element().is_some())
                                && a.base_type() == b.base_type()) => {}
                    ComparisonOperator::Native(Comparison::NullSafeEq)
                        if (matches!(left, Expr::Subquery { .. }) || matches!(right, Expr::Subquery { .. }))
                            && left.try_return_type().zip(right.try_return_type()).is_some_and(|(a, b)|
                                a.record_fields().is_some() && a == b) => {}
                    ComparisonOperator::Native(Comparison::NullSafeEq) => {
                        let (Expr::Call { function: Function::Record, operands: a, return_type: at, .. },
                             Expr::Call { function: Function::Record, operands: b, return_type: bt, .. }) =
                            (&*left, &*right) else { return Err(Error::Unsupported) };
                        if at.record_fields().is_none() || bt.record_fields().is_none() || a.len() != b.len()
                            || a.iter().zip(b.iter()).any(|(l, r)| l.sql_type() != r.sql_type())
                        {
                            return Err(Error::Unsupported);
                        }
                    }
                    ComparisonOperator::Native(Comparison::Eq | Comparison::Ne) => {
                        let operand = match &*right {
                            Expr::Quantified { query, .. } => query.as_ref(),
                            _ => &*right,
                        };
                        let (Some(a), Some(b)) = (left.try_return_type(), operand.try_return_type()) else {
                            return Err(Error::InvalidDefinition);
                        };
                        if !a.is_composite() || !b.is_composite() {
                            return Err(Error::Unsupported);
                        }
                        if a != b {
                            let lhs = self.catalog.record_fields(a.oid()).map_err(Error::Catalog)?;
                            let rhs = self.catalog.record_fields(b.oid()).map_err(Error::Catalog)?;
                            if lhs.slots.iter().flatten().map(SqlType::oid).ne(rhs.slots.iter().flatten().map(SqlType::oid)) {
                                return Err(Error::StaleDefinition);
                            }
                        }
                    }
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
            Predicate::Truth(_) | Predicate::Not(_) | Predicate::NullTest { .. }
            | Predicate::Exists { .. } | Predicate::Logical { .. } | Predicate::Like { .. } => {}
            Predicate::AutoIncrementNullTest { .. } => return Err(Error::Unsupported),
        }
        p.try_for_each_child_mut(|child| self.expr(child))
    }

    fn expressions(&mut self, values: &mut [Expr]) -> Result<(), Error<C::Error>> {
        for value in values {
            self.expr(value)?;
        }
        Ok(())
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
        from_function: bool,
    ) -> Result<&'e mut [Expr], Error<C::Error>> {
        match *function {
            Function::NullExtend => return Err(Error::Unsupported),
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
            Function::Sql { oid, supplied, operator } => {
                if let Some(op) = operator {
                    if self.catalog.operator_procedure(op).map_err(Error::Catalog)? != oid {
                        return Err(Error::InvalidDefinition);
                    }
                    self.references.operators.insert(op);
                }
                // Scalar SQL bodies currently have a closed, builtin-only
                // call graph. Check before loading to prevent cycles.
                if matches!(self.levels.first().and_then(|s| s.slots.first()), Some(Slot::Arguments(_))) {
                    return Err(Error::Unsupported);
                }
                let mut def = self.catalog.sql_function(oid).map_err(Error::Catalog)?;
                if def.args.iter().any(|ty| ty.oid().family().is_some()) {
                    use sql_types::postgres::polymorphic::{Family, PolymorphicTypes};
                    let mut types = PolymorphicTypes::default();
                    for (ty, operand) in def.args.iter().zip(operands.iter()) {
                        if let Some(actual) = operand.sql_type() {
                            if !types.bind_coerced(ty.oid(), &actual) {
                                return Err(Error::InvalidDefinition);
                            }
                        }
                    }
                    for oid in def.signature_types() {
                        if types.resolve(oid) != Oid::INVALID { continue; }
                        let family = match oid.family() {
                            Some(Family::Exact) => &mut types.exact,
                            Some(Family::Compatible) => &mut types.compatible,
                            None => continue,
                        };
                        if !matches!(oid, Oid::ANYARRAY | Oid::ANYCOMPATIBLEARRAY) || family.element == Oid::INVALID {
                            return Err(Error::InvalidDefinition);
                        }
                        family.array = if family.element.is_builtin() {
                            family.element.array_type()
                        } else {
                            self.catalog.record_array_oid(family.element).map_err(Error::Catalog)?
                        }.ok_or(Error::InvalidDefinition)?;
                    }
                    std::sync::Arc::make_mut(&mut def).specialize(types, |id| {
                        if let Some(oid) = id.as_builtin() {
                            return Ok(oid.sql_type());
                        }
                        operands.iter().filter_map(Expr::sql_type)
                            .chain([result.clone()])
                            .find(|ty| ty.oid() == id)
                            .or_else(|| operands.iter().filter_map(Expr::sql_type)
                                .find_map(|ty| ty.enum_element().filter(|e| e.oid() == id).cloned()))
                            .or_else(|| SqlType::composite(id))
                            .ok_or(Error::InvalidDefinition)
                    })?;
                }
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
                if (def.returns_set && !from_function) || def.result.oid() != result.oid()
                    || expected != operands.len()
                    || operands.iter().zip(&def.args).any(|(v, ty)| {
                        if ty.oid() == Oid::ANYENUM {
                            return v.sql_type().is_none_or(|arg| !arg.is_named_enum());
                        }
                        ty.oid() != Oid::ANYELEMENT && v.sql_type().is_some_and(|arg| arg.base_type().oid() != ty.oid())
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
                *sql = Some(def);
                self.references.procedures.insert(oid);
                return Ok(&mut operands[..supplied]);
            }
            Function::Procedure(proc) => {
                let routine = self.catalog.resolve_procedure(proc).map_err(Error::Catalog)?;
                if let Some(oid) = proc.operator.filter(|id| *id >= TypeOid::FIRST_USER) {
                    self.references.operators.insert(oid);
                }
                if routine.kind != ProcedureKind::Function {
                    return Err(Error::InvalidDefinition);
                }
                let mut array_type = None;
                use sql_types::postgres::Oid;
                let expected = if routine.result == Oid::ANYELEMENT && routine.args == [Oid::ANYARRAY] {
                    let array = operands.first().and_then(Expr::sql_type)
                        .ok_or(Error::InvalidDefinition)?;
                    let array = array.base_type();
                    array.array_element_oid().ok_or(Error::InvalidDefinition)?
                } else if routine.result == Oid::ANYCOMPATIBLEARRAY {
                    result.array_element_oid().ok_or(Error::InvalidDefinition)?;
                    result.oid()
                } else {
                    routine.result
                };
                // Position functions return an integer or integer array. Their
                // compatible family comes from the input array, not the result.
                let compatible = if routine.is_array_position() {
                    operands.first().and_then(Expr::try_return_type).ok_or(Error::InvalidDefinition)?
                } else {
                    &*result
                };
                if proc.variadic_array && (routine.args.len() != operands.len()
                    || operands.last().and_then(Expr::sql_type).and_then(|ty| ty.base_type().oid().array_element()).is_none())
                {
                    return Err(Error::InvalidDefinition);
                }
                if !routine.accepts_arity(operands.len())
                    || expected != result.oid()
                    || operands.iter().enumerate().any(|(index, v)| {
                        let ty = &routine.argument_type(index);
                        let actual = || v.sql_type().and_then(|t| t.base_type().builtin());
                        if *ty == Oid::ANY {
                            return false;
                        }
                        if *ty == Oid::ANYCOMPATIBLEARRAY {
                            return v.sql_type().is_none_or(|t| t.base_type().oid() != compatible.oid());
                        }
                        if *ty == Oid::ANYCOMPATIBLE {
                            let element = compatible.array_element_oid();
                            return v.sql_type().is_none_or(|t| {
                                Some(t.oid()) != element && Some(t.base_type().oid()) != element
                            });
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
                        if *ty == Oid::ANY_RANGE && routine.comparison.is_some() {
                            return actual() != Some(Oid::INT4_RANGE);
                        }
                        if *ty == sql_types::postgres::Oid::ANYARRAY {
                            // The unary array-to-element signature was checked above,
                            // including arrays of named records and enums.
                            if routine.result == Oid::ANYELEMENT && routine.args == [Oid::ANYARRAY] {
                                return false;
                            }
                            if v.try_return_type().is_some_and(|t| routine.renders_array(t.base_type())) {
                                return false;
                            }
                            if let Some(ty) = v.sql_type().filter(|t| t.enum_element().is_some()) {
                                return !routine.compares_arrays()
                                    || array_type.replace(ty.oid()).is_some_and(|t| t != ty.oid());
                            }
                            let Some(actual) = actual() else {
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
            Function::WholeRow(relation, levels) if !self.row_expression && result.record_fields().is_some() => {
                let fields = result.record_fields().ok_or(Error::InvalidDefinition)?;
                if !matches!(self.scope(levels)?.slots.get(relation.0), Some(Slot::Output(n)) if *n == fields.len())
                    || operands.len() != fields.len()
                    || operands.iter().zip(fields).any(|(v, (_, ty))| v.try_return_type() != Some(ty))
                {
                    return Err(Error::InvalidDefinition);
                }
            }
            // A local trigger row keeps its relation identity. A partition
            // clone returning a parent composite retains the mapped fields
            // in parent order via the record arm below.
            Function::WholeRow(relation, levels)
                if !self.row_expression || self.trigger_type == Some(result.oid()) => {
                // Persist the range-table identity, not a snapshot of the
                // attributes. The row type is the stable dependency even
                // after CREATE OR REPLACE VIEW adds output columns.
                let Some(Slot::Base(oid)) = self.scope(levels)?.slots.get(relation.0) else {
                    return Err(Error::InvalidDefinition);
                };
                let source = &self.relations[oid];
                if source.row_type != result.oid() {
                    return Err(Error::InvalidDefinition);
                }
                *operands = match self.direction {
                    Direction::Store => Box::default(),
                    Direction::Load if operands.is_empty() => source.attributes.range(1..)
                        .map(|(_, (id, ty))| {
                            let value = ColumnRef::Column(Var {
                                relation,
                                identity: ColumnIdentity::Catalog(*id),
                                column_type: sql_types::ColumnDesc::new(ty.clone(), true),
                                width: catalog_types::ColumnWidth::Default,
                                generated: false,
                            });
                            Ok(if levels == 0 { Expr::Column(value) } else { Expr::OuterColumn { value, levels } })
                        })
                        .collect::<Result<_, _>>()?,
                    Direction::Load => return Err(Error::InvalidDefinition),
                };
                self.references.row_types.insert(result.oid());
                return Ok(&mut []);
            }
            // Anonymous ROW constructors have no persistent attribute numbers.
            // Their operands are still walked and checked below.
            Function::Record if result.record_fields().is_some() => {
                let fields = result.record_fields().ok_or(Error::InvalidDefinition)?;
                if fields.len() != operands.len() {
                    return Err(Error::InvalidDefinition);
                }
            }
            Function::Record | Function::RecordLiteral | Function::WholeRow(..) => {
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
            Function::RangeConstructor(_) => return Err(Error::Unsupported),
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
            Function::DomainCast(..)
                if self.row_expression
                    && !matches!(
                        self.levels.first().and_then(|s| s.slots.first()),
                        Some(Slot::Arguments(_) | Slot::ArgumentDefault)
                    ) =>
            {
                return Err(Error::Unsupported);
            }
            Function::DomainCast(oid, _) => {
                let [input] = operands.as_ref() else { return Err(Error::InvalidDefinition) };
                if self.catalog.domain_type(oid).map_err(Error::Catalog)?.as_ref() != Some(result) {
                    return Err(Error::InvalidDefinition);
                }
                // The child is visited after the parent. Its stored enum labels
                // may still predate a rename even when the base OID agrees.
                let mut source = input.sql_type().ok_or(Error::InvalidDefinition)?;
                self.column_type(&mut source, result.base_type())?;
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
            Function::SqlJson(options) => {
                use sql_types::postgres::sql_json::{Behavior, Operation};
                let arity = operands.len();
                let valid = match options.op {
                    Operation::Exists | Operation::Value | Operation::Query => {
                        let inputs = if options.column { 1 } else { 3 };
                        let defaults = usize::from(options.empty == Behavior::Default)
                            + usize::from(options.error == Behavior::Default);
                        arity == inputs + defaults
                    }
                    Operation::Array => true,
                    Operation::Object => arity.is_multiple_of(2),
                    Operation::Ordinality => arity == 0,
                    Operation::Nested | Operation::Table => {
                        let skip = if options.op == Operation::Table { 3 } else { 1 };
                        arity > skip
                            && result.record_fields().is_some_and(|fields| {
                                let mut width = 0;
                                for column in &operands[skip..] {
                                    let Expr::Call {
                                        function: Function::SqlJson(opt),
                                        return_type,
                                        ..
                                    } = column
                                    else {
                                        return false;
                                    };
                                    width += match opt.op {
                                        Operation::Nested => {
                                            let Some(children) = return_type.record_fields() else {
                                                return false;
                                            };
                                            children.len()
                                        }
                                        Operation::Ordinality => 1,
                                        Operation::Exists | Operation::Value | Operation::Query
                                            if opt.column =>
                                        {
                                            1
                                        }
                                        _ => return false,
                                    };
                                }
                                width == fields.len()
                            })
                    }
                    _ => arity == 1,
                };
                if !valid {
                    return Err(Error::InvalidDefinition);
                }
            }
            Function::JsonRecord { pretty } => {
                let Some((Expr::Call { function: Function::WholeRow(..) | Function::Record | Function::RecordLiteral,
                    operands: fields, .. }, names)) = operands.split_first() else { return Err(Error::InvalidDefinition) };
                let names = if pretty {
                    let Some((flag, names)) = names.split_first() else { return Err(Error::InvalidDefinition) };
                    if flag.sql_type().and_then(|t| t.builtin()) != Some(TypeOid::BOOL) { return Err(Error::InvalidDefinition) }
                    names
                } else { names };
                if result.oid() != TypeOid::JSON || names.len() != fields.len()
                    || !names.iter().all(|e| e.sql_type().and_then(|t| t.builtin()) == Some(TypeOid::TEXT)) {
                    return Err(Error::InvalidDefinition);
                }
            }
            Function::UnnestArrays => {
                let fields = result.record_fields().ok_or(Error::InvalidDefinition)?;
                if !from_function || operands.len() < 2 || operands.len() != fields.len()
                    || operands.iter().zip(fields).any(|(array, (_, element))| {
                        array.try_return_type().and_then(|ty| ty.base_type().oid().array_element()) != Some(element.oid())
                    })
                {
                    return Err(Error::InvalidDefinition);
                }
            }
            Function::ArrayConstructor => {
                let element = if let Some(element) = result.record_element().or_else(|| result.enum_element().map(SqlType::oid)) {
                    if self.catalog.record_array_oid(element).map_err(Error::Catalog)? != Some(result.oid()) {
                        return Err(Error::InvalidDefinition);
                    }
                    self.references.row_types.insert(element);
                    element
                } else {
                    result.oid().array_element().ok_or(Error::InvalidDefinition)?
                };
                // A rectangular constructor contains either scalars or subarrays
                // of the result type. Its dimensionality isn't part of the type OID.
                let nested = result.record_element().is_none()
                    && operands.first().and_then(Expr::try_return_type).is_some_and(|t| t.oid() == result.oid());
                let expected = if nested { result.oid() } else { element };
                if operands.iter().any(|v| v.sql_type().map(|ty| ty.oid()) != Some(expected)) {
                    return Err(Error::InvalidDefinition);
                }
            }
            Function::ArrayComparison { procedure, .. } => {
                let proc = self.catalog.resolve_procedure(procedure).map_err(Error::Catalog)?;
                let [input, array] = operands.as_ref() else { return Err(Error::InvalidDefinition) };
                if let Some(ty) = array.sql_type().and_then(|ty| ty.enum_element().cloned()) {
                    if proc.args != [Oid::ANYENUM, Oid::ANYENUM] || proc.comparison.is_none()
                        || result.oid() != Oid::BOOL || procedure.operator.is_none()
                        || input.sql_type().map(|input| input.oid()) != Some(ty.oid()) {
                        return Err(Error::InvalidDefinition);
                    }
                } else if input.sql_type().map(|ty| ty.base_type().oid()) != proc.args.first().copied()
                    || result.oid() != Oid::BOOL || procedure.operator.is_none()
                    || proc.result != Oid::BOOL || proc.args.len() != 2
                    || array.sql_type().and_then(|ty| ty.array_storage_element()) != Some(proc.args[1])
                {
                    return Err(Error::InvalidDefinition);
                }
            }
            Function::ArraySubscript(spec) => {
                let [base, bounds @ ..] = operands.as_ref() else { return Err(Error::InvalidDefinition) };
                let ty = base.sql_type().ok_or(Error::InvalidDefinition)?;
                let array = ty.base_type().oid();
                if spec.axes().is_empty() || spec.arity() != bounds.len() {
                    return Err(Error::InvalidDefinition);
                }
                if array == Oid::JSONB {
                    if spec.is_slice() || bounds.len() != 1 || result.oid() != Oid::JSONB
                        || bounds[0].sql_type().is_none_or(|t| !matches!(t.oid(), Oid::INT4 | Oid::TEXT))
                    {
                        return Err(Error::InvalidDefinition);
                    }
                } else {
                    let element = ty.base_type().record_element().or_else(|| array.subscript_element()).ok_or(Error::InvalidDefinition)?;
                    if bounds.iter().any(|v| v.sql_type().is_none_or(|t| t.oid() != Oid::INT4))
                        || result.oid() != if spec.is_slice() { array } else { element }
                    {
                        return Err(Error::InvalidDefinition);
                    }
                }
            }
            Function::ArrayElement | Function::ArrayMember => {
                let [array, _] = operands.as_ref() else { return Err(Error::InvalidDefinition) };
                let element = array.sql_type().and_then(|t| t.base_type().array_element_oid())
                    .ok_or(Error::InvalidDefinition)?;
                if result.oid() != if matches!(function, Function::ArrayElement) { element } else { Oid::BOOL } {
                    return Err(Error::InvalidDefinition);
                }
            }
            Function::MinMax { .. } if operands.is_empty() || operands.iter().any(|v| {
                v.sql_type().map(|ty| ty.oid()) != Some(result.oid())
            }) => return Err(Error::InvalidDefinition),
            Function::CatalogCast { cast, context } => {
                if cast.context > context || operands.len() != 1
                    || operands[0].sql_type().is_none_or(|ty| ty.oid() != cast.source && ty.base_type().oid() != cast.source)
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

    // Catalog lookups and enum reconstruction must not reserve stack
    // space in every parent frame of a nested function call.
    fn validate_literal(&mut self, literal: &mut crate::Literal) -> Result<(), Error<C::Error>> {
        if let crate::LiteralForm::EnumMember(member) = literal.form {
            let oid = literal.return_type.oid();
            let ty = self.catalog.enum_type(oid).map_err(Error::Catalog)?;
            if !literal.bytes.is_empty() || !literal.return_type.is_named_enum()
                || ty.enum_members().and_then(|m| m.label(member)).is_none()
            {
                return Err(Error::InvalidDefinition);
            }
            literal.return_type = ty;
            self.references.row_types.insert(oid);
        } else if literal.form == crate::LiteralForm::EnumArray {
            let oid = literal.return_type.oid();
            let element = literal.return_type.enum_element().ok_or(Error::InvalidDefinition)?.oid();
            if self.catalog.record_array_oid(element).map_err(Error::Catalog)? != Some(oid) {
                return Err(Error::InvalidDefinition);
            }
            let current = self.catalog.enum_type(element).map_err(Error::Catalog)?;
            let ty = SqlType::enum_array(oid, current).ok_or(Error::InvalidDefinition)?;
            let stored = std::str::from_utf8(&literal.bytes).map_err(|_| Error::InvalidDefinition)?;
            ty.enum_array_text(stored).ok_or(Error::InvalidDefinition)?;
            literal.return_type = ty;
            self.references.row_types.insert(element);
        }
        Ok(())
    }

    pub(super) fn visit_expr(
        &mut self, mut expr: &mut Expr, mut preserve_result: bool,
    ) -> Result<(), Error<C::Error>> {
        // Finish a call's catalog checks before visiting its operands. Only
        // pending siblings need storage, so a unary chain uses constant space.
        let mut pending = Vec::new();
        loop {
            if !expr.valid_condition_inputs() {
                return Err(Error::InvalidDefinition);
            }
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
            // Result descriptors are stored independently of literals and
            // columns, including on intermediate expressions.
            let result = match expr {
                // Field validation first checks the stored record layout.
                Expr::Call { function: Function::Field(_), .. } => None,
                Expr::Call { return_type, .. } | Expr::Coalesce { return_type, .. } => Some(return_type),
                Expr::Subquery { return_type, .. } | Expr::OutputRef { return_type, .. }
                | Expr::OuterOutput { return_type, .. } => return_type.as_mut(),
                Expr::Case(c) => c.return_type.as_mut(),
                Expr::Aggregate(a) => a.return_type.as_mut(),
                Expr::Window(w) => w.return_type.as_mut(),
                _ => None,
            };
            if let Some(ty) = result { self.refresh_enum_result(ty)?; }
            match expr {
                field @ Expr::Call { function: Function::Field(_), .. } => {
                    self.visit_value(field, preserve_result)?;
                }
                Expr::Call { function, sql, operands, return_type, .. } => {
                    let children = self.call_operands(function, sql, operands, return_type, false)?;
                    if let Some((first, rest)) = children.split_first_mut() {
                        pending.extend(rest.iter_mut().rev());
                        expr = first;
                        preserve_result = true;
                        continue;
                    }
                }
                other => self.visit_value(other, preserve_result)?,
            }
            let Some(next) = pending.pop() else { return Ok(()) };
            expr = next;
            preserve_result = true;
        }
    }

    // Field reads must adapt their result after the input record is remapped.
    fn visit_value(
        &mut self, expr: &mut Expr, preserve_result: bool,
    ) -> Result<(), Error<C::Error>> {
        match expr {
            // Query execution supplies transaction time, just as the writer
            // does for defaults. Store the clock expression, never its value.
            Expr::StatementTimestamp { .. } => return Ok(()),
            Expr::Parameter(crate::BoundParameter::Prepare { index, sql_type: Some(ty) }) if !self.parameters.is_empty() => {
                return if self.parameters.get(*index) == Some(ty) { Ok(()) }
                    else { Err(Error::InvalidDefinition) };
            }
            Expr::Literal(literal) => self.validate_literal(literal)?,
            Expr::Column(c) => return self.column(c, 0),
            Expr::OuterColumn { levels, value } if *levels > 0 => return self.column(value, *levels),
            Expr::Call { function: Function::Field(slot), operands, return_type, .. } => {
                let [value] = operands.as_mut() else { return Err(Error::InvalidDefinition) };
                let ty = value.try_return_type().ok_or(Error::InvalidDefinition)?.base_type();
                if let Some(fields) = ty.record_fields() {
                    if fields.get(*slot).map(|(_, ty)| ty) != Some(return_type) {
                        return Err(Error::InvalidDefinition);
                    }
                    self.refresh_enum_result(return_type)?;
                    return self.expr(value);
                }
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
            Expr::Collate { value, target } => {
                self.expr(value)?;
                let source = value.sql_type().ok_or(Error::InvalidDefinition)?;
                return self.catalog.check_collation(&source, target).map_err(Error::Catalog);
            }
            Expr::Predicate(p) => return self.predicate(p),
            Expr::Aggregate(a) => {
                if let Some(owner) = a.ordered_alias {
                    let kernel = self.catalog.ordered_aggregate_kernel(owner).map_err(Error::Catalog)?;
                    if owner < TypeOid::FIRST_USER || kernel.is_none() || kernel != a.function.map(|p| p.oid) {
                        return Err(Error::InvalidDefinition);
                    }
                    self.references.procedures.insert(owner);
                }
                if let Some(proc) = a.function {
                    if let Some(kind) = ::sql_types::postgres::builtins::procedure::ordered_set(proc.oid) {
                        self.ordered_call(proc, a, kind)?;
                    } else {
                        self.call(proc, &a.arguments, a.return_type.as_ref(), ProcedureKind::Aggregate)?;
                    }
                } else if a.distinct || a.filter.is_some() || !a.order.is_empty() || a.arguments.is_empty()
                    || a.arguments.len() > 31 || a.return_type != Some(Oid::INT4.sql_type()) {
                    return Err(Error::InvalidDefinition);
                }
            }
            Expr::Window(w) => {
                if ::sql_types::postgres::builtins::procedure::ordered_set(w.function.oid).is_some() {
                    return Err(Error::InvalidDefinition);
                }
                if let Some(oid)=w.alias {self.references.procedures.insert(oid);}
                let kind = if w.aggregate { ProcedureKind::Aggregate } else { ProcedureKind::Window };
                self.call(w.function, &w.arguments, w.return_type.as_ref(), kind)?;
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
            | Expr::SignedInteger { .. }
            | Expr::UnsignedInteger { .. } => {}
            Expr::OutputRef { index, .. } if index.0 < self.scope(0)?.targets => {}
            Expr::OuterOutput { index, levels, .. }
                if *levels > 0 && index.0 < self.scope(*levels)?.targets => {}
            Expr::Subquery { index, .. } if *index < self.scope(0)?.subqueries.len() => {}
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
