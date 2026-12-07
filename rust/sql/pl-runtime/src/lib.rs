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

//! Execution of bound stored programs. A frame borrows no host state and can
//! suspend at a SQL request while the session enters another stored routine.

use sql_scalar::{NodeId, Program as Expressions, Truth, Value};
use std::sync::Arc;

mod conditions;
mod routine_display;
pub mod compiler;
pub use conditions::{
    Condition, Handler, Matcher, Resignal, Severity, Signal, SignalOperands, SignalTarget,
};

pub type Slot = usize;
pub type Address = usize;
pub type SqlId = u32;

#[derive(Clone, Debug)]
pub enum Instruction {
    Assign {
        slot: Slot,
        expression: NodeId,
    },
    Evaluate(NodeId),
    Branch {
        condition: NodeId,
        otherwise: Address,
    },
    Jump(Address),
    ClearDiagnostics,
    ApplyDeferredWarnings,
    Sql {
        command: SqlId,
        bindings: Box<[NodeId]>,
        outputs: Box<[Slot]>,
    },
    OrderedCall {
        command: SqlId,
        bindings: Box<[NodeId]>,
        outputs: Box<[Slot]>,
    },
    CachedSessionRead {
        command: SqlId,
        output: Slot,
    },
    Cursor {
        slot: Slot,
        action: CursorAction,
        command: SqlId,
        bindings: Box<[NodeId]>,
        outputs: Box<[Slot]>,
    },
    Return(Option<NodeId>),
    Raise(Condition),
    CaseNotFound,
    Signal(Signal),
    Resignal(Resignal),
    SignalFromExpressions(SignalOperands),
    EndHandler,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CursorAction {
    Open,
    Fetch,
    Close,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CursorError {
    AlreadyOpen,
    NotOpen,
}

#[derive(Debug)]
pub struct Program {
    instructions: Box<[Instruction]>,
    expressions: Expressions,
    outputs: Box<[Slot]>,
    handlers: Box<[Handler]>,
    warning_scopes: Box<[WarningScope]>,
    slots: usize,
    cursor_slots: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidProgram;

#[derive(Clone, Copy, Debug)]
pub struct WarningScope {
    pub request: Address,
    pub start: Address,
    pub end: Address,
}

impl WarningScope {
    fn contains(self, address: Address) -> bool {
        self.start <= address && address <= self.end
    }
}

impl Program {
    pub fn prepare(
        instructions: Vec<Instruction>,
        expressions: Expressions,
        outputs: Vec<Slot>,
        slots: usize,
    ) -> Result<Self, InvalidProgram> {
        let valid_slot = |slot| slot < slots;
        let valid_expr = |root| expressions.contains(root);
        // The address following the last instruction is implicit fallthrough.
        let valid_address = |address| address <= instructions.len();
        let mut cursor_slots = 0;
        for statement in &instructions {
            let valid = match statement {
                Instruction::Assign { slot, expression } => {
                    valid_slot(*slot) && valid_expr(*expression)
                }
                Instruction::Evaluate(expression) => valid_expr(*expression),
                Instruction::Branch {
                    condition,
                    otherwise,
                } => valid_expr(*condition) && valid_address(*otherwise),
                Instruction::Jump(address) => valid_address(*address),
                Instruction::Sql {
                    bindings, outputs, ..
                } | Instruction::OrderedCall {
                    bindings, outputs, ..
                } => {
                    bindings.iter().copied().all(valid_expr)
                        && outputs.iter().copied().all(valid_slot)
                }
                Instruction::CachedSessionRead { output, .. } => valid_slot(*output),
                Instruction::Cursor {
                    slot,
                    action,
                    bindings,
                    outputs,
                    ..
                } => {
                    if !valid_slot(*slot) {
                        return Err(InvalidProgram);
                    }
                    cursor_slots = cursor_slots.max(slot + 1);
                    match action {
                        CursorAction::Open => {
                            outputs.is_empty() && bindings.iter().copied().all(valid_expr)
                        }
                        CursorAction::Fetch => {
                            bindings.is_empty() && outputs.iter().copied().all(valid_slot)
                        }
                        CursorAction::Close => bindings.is_empty() && outputs.is_empty(),
                    }
                }
                Instruction::Return(expression) => expression.is_none_or(valid_expr),
                Instruction::SignalFromExpressions(signal) => {
                    signal.mysql_errno.is_none_or(valid_expr)
                        && signal.message.is_none_or(valid_expr)
                }
                Instruction::Raise(_)
                | Instruction::CaseNotFound
                | Instruction::Signal(_)
                | Instruction::Resignal(_)
                | Instruction::ClearDiagnostics
                | Instruction::ApplyDeferredWarnings
                | Instruction::EndHandler => true,
            };
            if !valid {
                return Err(InvalidProgram);
            }
        }
        if !outputs.iter().copied().all(valid_slot) {
            return Err(InvalidProgram);
        }
        Ok(Self {
            instructions: instructions.into_boxed_slice(),
            expressions,
            outputs: outputs.into_boxed_slice(),
            handlers: Box::new([]),
            warning_scopes: Box::new([]),
            slots,
            cursor_slots,
        })
    }

    pub fn with_handlers(mut self, handlers: Vec<Handler>) -> Result<Self, InvalidProgram> {
        if !handlers
            .iter()
            .all(|handler| handler.valid(self.instructions.len()))
        {
            return Err(InvalidProgram);
        }
        self.handlers = handlers.into_boxed_slice();
        Ok(self)
    }

    pub fn with_warning_scopes(
        mut self,
        mut scopes: Vec<WarningScope>,
    ) -> Result<Self, InvalidProgram> {
        scopes.sort_unstable_by_key(|scope| scope.request);
        if scopes.windows(2).any(|pair| pair[0].request == pair[1].request)
            || scopes.iter().any(|scope| {
                scope.request < scope.start || scope.request >= scope.end
                    || !matches!(self.instructions.get(scope.request), Some(Instruction::Sql { .. }))
                    || !matches!(
                        self.instructions.get(scope.end),
                        Some(Instruction::ApplyDeferredWarnings | Instruction::Return(_))
                    )
            })
        {
            return Err(InvalidProgram);
        }
        self.warning_scopes = scopes.into_boxed_slice();
        Ok(self)
    }

    fn warning_scope(&self, address: Address) -> Option<WarningScope> {
        self.warning_scopes
            .binary_search_by_key(&address, |scope| scope.request)
            .ok()
            .map(|index| self.warning_scopes[index])
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameId(u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RequestId {
    frame: FrameId,
    ordinal: u64,
}

#[derive(Debug, PartialEq)]
pub struct SqlRequest {
    pub id: RequestId,
    pub command: SqlId,
    pub bindings: Vec<Value>,
    pub ordered: bool,
}

#[derive(Debug, PartialEq)]
pub struct StackedDiagnostics<'a> {
    pub condition: &'a Condition,
    pub count: u32,
}

#[derive(Debug, PartialEq)]
pub enum SqlReply {
    Values(Vec<Value>),
    Warnings {
        values: Vec<Value>,
        conditions: Vec<Condition>,
    },
    Unchanged(Option<Condition>),
    Failure {
        condition: Condition,
        written: Vec<Value>,
    },
}

#[derive(Clone, Copy, Default)]
pub struct WarningWindow {
    pub first: u32,
    pub total: u32,
    pub reset: bool,
}

#[derive(Debug, PartialEq)]
pub enum Fault {
    Scalar(sql_scalar::Error),
    Sql(Condition),
    Signal(Condition),
    CaseNotFound,
    Cancelled,
    Cursor(CursorError),
    InvalidProgram,
}

#[derive(Debug, PartialEq)]
pub enum Return {
    FellThrough,
    Procedure,
    Value(Value),
}

#[derive(Debug, PartialEq)]
pub struct Completion {
    pub returned: Return,
    pub outputs: Vec<Value>,
    pub restore_diagnostics: bool,
    pub consume_warning: bool,
}

#[derive(Debug, PartialEq)]
pub enum Event {
    Sql(SqlRequest),
    ClearDiagnostics,
    WarningConsumed,
    CheckStatus,
    HandlerBoundary,
    HandlerExited,
    Warning(Condition),
    Complete(Result<Completion, Fault>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProtocolError {
    InvalidFrame,
    WrongReply,
    InvalidOutputCount,
    InvalidInputCount,
    IdentifierExhausted,
}

struct Frame {
    id: FrameId,
    program: Arc<Program>,
    locals: Vec<Value>,
    next: Address,
    pending: Option<RequestId>,
    ordinal: u64,
    handlers: Vec<ActiveHandler>,
    deferred_warnings: Vec<DeferredWarning>,
    open_cursors: Vec<bool>,
    session_reads: Vec<Address>,
}

struct DeferredWarning {
    scope: WarningScope,
    ordinal: u32,
    condition: Condition,
}

struct ActiveHandler {
    body: std::ops::Range<Address>,
    origin: Address,
    depth: usize,
    resume: Address,
    condition: Condition,
    warning_count: u32,
    unpublished_warning: bool,
}

impl ActiveHandler {
    fn diagnostics(&self) -> StackedDiagnostics<'_> {
        StackedDiagnostics {
            condition: &self.condition,
            count: self.warning_count.saturating_add(1 + u32::from(self.unpublished_warning)),
        }
    }
}

enum Progress {
    Running,
    ClearDiagnostics,
    WarningConsumed,
    HandlerBoundary,
    HandlerExited,
    Warning(Condition),
    Sql(SqlRequest),
    Return { returned: Return, consume_warning: bool },
}

impl Frame {
    fn run_one(&mut self, context: sql_scalar::TemporalContext<'_>) -> Result<Progress, Fault> {
        let Some(statement) = self.program.instructions.get(self.next) else {
            return Ok(Progress::Return { returned: Return::FellThrough, consume_warning: false });
        };
        let eval = |expression| self.program.expressions.evaluate_with_context(expression, &self.locals, context);
        let mut next = self.next + 1;
        match statement {
            Instruction::Assign { slot, expression } => {
                self.locals[*slot] = eval(*expression).map_err(Fault::Scalar)?;
            }
            Instruction::Evaluate(expression) => {
                eval(*expression).map_err(Fault::Scalar)?;
            }
            Instruction::Jump(address) => next = *address,
            Instruction::ClearDiagnostics => {
                self.deferred_warnings.clear();
                self.next = next;
                return Ok(Progress::ClearDiagnostics);
            }
            Instruction::ApplyDeferredWarnings => {
                while let Some(index) = self.deferred_warnings.iter()
                    .position(|warning| warning.scope.end == self.next)
                {
                    let warning = self.deferred_warnings.remove(index);
                    if self.handle(warning.condition, false).is_ok() {
                        return Ok(Progress::HandlerBoundary);
                    }
                }
            }
            Instruction::Branch {
                condition,
                otherwise,
            } => {
                let condition = eval(*condition)
                    .and_then(|value| Ok(value.truth()?))
                    .map_err(Fault::Scalar)?;
                if condition != Truth::True {
                    next = *otherwise;
                }
            }
            Instruction::Return(expression) => {
                let returned = match expression {
                    Some(expression) => Return::Value(eval(*expression).map_err(Fault::Scalar)?),
                    None => Return::Procedure,
                };
                // RETURN has already initiated control transfer. A matching
                // warning is consumed without running the handler body.
                let consume_warning = self.deferred_warnings.iter().any(|warning| {
                    self.matching_handler(warning.scope.end, &warning.condition).is_some()
                });
                return Ok(Progress::Return { returned, consume_warning });
            }
            Instruction::Raise(condition) => return Err(Fault::Sql(condition.clone())),
            Instruction::CaseNotFound => return Err(Fault::CaseNotFound),
            Instruction::Signal(signal) => return Self::raise_user_condition(signal.condition()),
            Instruction::Resignal(resignal) => {
                let handler = self.handlers.last().ok_or(Fault::InvalidProgram)?;
                return Self::raise_user_condition(resignal.condition(&handler.condition));
            }
            Instruction::SignalFromExpressions(signal) => {
                let caught = self.handlers.last().map(|handler| &handler.condition);
                return Self::raise_user_condition(signal.condition(caught, eval)?);
            }
            Instruction::EndHandler => {
                let handler = self.handlers.pop().ok_or(Fault::InvalidProgram)?;
                self.next = handler.resume;
                return Ok(Progress::HandlerExited);
            }
            Instruction::CachedSessionRead { .. }
                if self.session_reads.contains(&self.next) => {}
            Instruction::Sql { command, .. }
            | Instruction::OrderedCall { command, .. }
            | Instruction::Cursor { command, .. }
            | Instruction::CachedSessionRead { command, .. } => {
                if let Instruction::Cursor { slot, action, .. } = statement {
                    match (*action, self.open_cursors[*slot]) {
                        (CursorAction::Open, true) => {
                            return Err(Fault::Cursor(CursorError::AlreadyOpen))
                        }
                        (CursorAction::Fetch | CursorAction::Close, false) => {
                            return Err(Fault::Cursor(CursorError::NotOpen));
                        }
                        _ => {}
                    }
                }
                let input: &[NodeId] = match statement {
                    Instruction::Sql { bindings, .. } | Instruction::Cursor { bindings, .. } => {
                        self.session_reads.clear();
                        bindings
                    }
                    Instruction::CachedSessionRead { .. } => &[],
                    Instruction::OrderedCall { .. } => {
                        self.session_reads.clear();
                        &[]
                    }
                    _ => unreachable!("only host effects can issue a request"),
                };
                let bindings = input
                    .iter()
                    .copied()
                    .map(eval)
                    .collect::<Result<_, _>>()
                    .map_err(Fault::Scalar)?;
                let id = RequestId {
                    frame: self.id,
                    ordinal: self.ordinal,
                };
                self.pending = Some(id);
                return Ok(Progress::Sql(SqlRequest {
                    id,
                    command: *command,
                    bindings,
                    ordered: matches!(statement, Instruction::OrderedCall { .. }),
                }));
            }
        }
        let consume_warning = next != self.next + 1 && self.leave_warning_scopes(next);
        self.next = next;
        if consume_warning {
            return Ok(Progress::WarningConsumed);
        }
        Ok(Progress::Running)
    }

    fn leave_warning_scopes(&mut self, destination: Address) -> bool {
        if self.deferred_warnings.is_empty() {
            return false;
        }
        let consumes_warning = self.deferred_warnings.iter().any(|warning| {
            !warning.scope.contains(destination)
                && self.matching_handler(warning.scope.end, &warning.condition).is_some()
        });
        if consumes_warning {
            self.deferred_warnings.clear();
        } else {
            self.deferred_warnings.retain(|warning| warning.scope.contains(destination));
        }
        consumes_warning
    }

    fn raise_user_condition(condition: Condition) -> Result<Progress, Fault> {
        if condition.severity == Severity::Warning {
            Ok(Progress::Warning(condition))
        } else {
            Err(Fault::Signal(condition))
        }
    }

    fn matching_handler(&self, address: Address, condition: &Condition) -> Option<&Handler> {
        let mut best = None;
        for handler in &self.program.handlers {
            if self
                .handlers
                .iter()
                .any(|active| active.body.start == handler.entry)
            {
                continue;
            }
            let rank = handler
                .rank(address, condition)
                .map(|rank| (true, rank))
                .or_else(|| {
                    // An enclosing handler can catch a failure from a relocated handler body.
                    // Give precedence to bindings for the actual statement and its continuation.
                    self.handlers.iter().rev().find_map(|active| {
                        if handler.depth < active.depth {
                            handler.rank(active.origin, condition).map(|rank| (false, rank))
                        } else {
                            None
                        }
                    })
                });
            let Some(rank) = rank else {
                continue;
            };
            if best.is_none_or(|(previous, _)| rank > previous) {
                best = Some((rank, handler));
            }
        }
        best.map(|(_, handler)| handler)
    }

    fn handle(&mut self, condition: Condition, unpublished_warning: bool) -> Result<(), Condition> {
        let Some((entry, body_end, resume, depth)) = self.matching_handler(self.next, &condition)
            .map(|handler| (handler.entry, handler.body_end, handler.resume, handler.depth))
        else {
            return Err(condition);
        };
        self.deferred_warnings.clear();
        while self
            .handlers
            .last()
            .is_some_and(|active| !active.body.contains(&resume))
        {
            self.handlers.pop();
        }
        self.handlers.push(ActiveHandler {
            body: entry..body_end,
            origin: self.next,
            depth,
            resume,
            condition,
            warning_count: 0,
            unpublished_warning,
        });
        self.next = entry;
        Ok(())
    }

    fn prune_warnings(warnings: &mut Vec<DeferredWarning>, window: WarningWindow) {
        if window.reset {
            warnings.clear();
        } else {
            warnings.retain(|warning| warning.ordinal >= window.first);
        }
    }
}

#[derive(Default)]
pub struct Runtime {
    admitted_calls: Vec<(u64, u64)>,
    frames: Vec<Frame>,
    last_frame: u64,
}

impl Runtime {
    pub fn admit_call(&mut self, package: u64, routine: u64, allowed_reentries: usize) -> bool {
        let identity = (package, routine);
        if self.admitted_calls.iter().filter(|&&call| call == identity).count() > allowed_reentries {
            return false;
        }
        self.admitted_calls.push(identity);
        true
    }

    pub fn release_call(&mut self, package: u64, routine: u64) -> bool {
        if self.admitted_calls.last() != Some(&(package, routine)) {
            return false;
        }
        self.admitted_calls.pop();
        true
    }

    pub fn enter(
        &mut self,
        program: Arc<Program>,
        mut inputs: Vec<Value>,
    ) -> Result<FrameId, ProtocolError> {
        if inputs.len() > program.slots {
            return Err(ProtocolError::InvalidInputCount);
        }
        if self
            .frames
            .last()
            .is_some_and(|frame| frame.pending.is_none())
        {
            return Err(ProtocolError::InvalidFrame);
        }
        self.last_frame = self
            .last_frame
            .checked_add(1)
            .ok_or(ProtocolError::IdentifierExhausted)?;
        let id = FrameId(self.last_frame);
        let open_cursors = vec![false; program.cursor_slots];
        inputs.resize(program.slots, Value::Null);
        self.frames.push(Frame {
            id,
            program,
            locals: inputs,
            next: 0,
            pending: None,
            ordinal: 0,
            handlers: Vec::new(),
            deferred_warnings: Vec::new(),
            open_cursors,
            session_reads: Vec::new(),
        });
        Ok(id)
    }

    pub fn step(&mut self, id: FrameId, budget: usize) -> Result<Event, ProtocolError> {
        self.step_with_context(id, budget, sql_scalar::TemporalContext::default())
    }

    pub fn step_with_context(
        &mut self, id: FrameId, budget: usize, context: sql_scalar::TemporalContext<'_>,
    ) -> Result<Event, ProtocolError> {
        let frame = self.current(id)?;
        if frame.pending.is_some() {
            return Err(ProtocolError::WrongReply);
        }
        for _ in 0..budget {
            match frame.run_one(context) {
                Ok(Progress::Running) => {}
                Ok(Progress::ClearDiagnostics) => return Ok(Event::ClearDiagnostics),
                Ok(Progress::WarningConsumed) => return Ok(Event::WarningConsumed),
                Ok(Progress::HandlerBoundary) => return Ok(Event::HandlerBoundary),
                Ok(Progress::HandlerExited) => return Ok(Event::HandlerExited),
                Ok(Progress::Warning(condition)) => match frame.handle(condition, true) {
                    Ok(()) => return Ok(Event::HandlerBoundary),
                    Err(unhandled) => {
                        frame.next += 1;
                        return Ok(Event::Warning(unhandled));
                    }
                },
                Ok(Progress::Sql(request)) => return Ok(Event::Sql(request)),
                Ok(Progress::Return { returned, consume_warning }) => {
                    let restore_diagnostics = consume_warning || !frame.handlers.is_empty();
                    let outputs = frame
                        .program
                        .outputs
                        .iter()
                        .map(|&slot| frame.locals[slot].clone())
                        .collect();
                    self.frames.pop();
                    return Ok(Event::Complete(Ok(Completion {
                        returned,
                        outputs,
                        restore_diagnostics,
                        consume_warning,
                    })));
                }
                Err(Fault::Sql(condition)) => {
                    if let Err(unhandled) = frame.handle(condition, false) {
                        self.frames.pop();
                        return Ok(Event::Complete(Err(Fault::Sql(unhandled))));
                    }
                    return Ok(Event::HandlerBoundary);
                }
                Err(Fault::Signal(condition)) => {
                    if let Err(unhandled) = frame.handle(condition, false) {
                        self.frames.pop();
                        return Ok(Event::Complete(Err(Fault::Signal(unhandled))));
                    }
                    return Ok(Event::HandlerBoundary);
                }
                Err(Fault::Scalar(error)) => {
                    if let Some(condition) = conditions::scalar_condition(error) {
                        if frame.handle(condition, false).is_ok() {
                            return Ok(Event::HandlerBoundary);
                        }
                    }
                    self.frames.pop();
                    return Ok(Event::Complete(Err(Fault::Scalar(error))));
                }
                Err(Fault::CaseNotFound) => {
                    if frame.handle(conditions::case_not_found(), false).is_ok() {
                        return Ok(Event::HandlerBoundary);
                    }
                    self.frames.pop();
                    return Ok(Event::Complete(Err(Fault::CaseNotFound)));
                }
                Err(Fault::Cursor(error)) => {
                    if frame.handle(error.condition(), false).is_ok() {
                        return Ok(Event::HandlerBoundary);
                    }
                    self.frames.pop();
                    return Ok(Event::Complete(Err(Fault::Cursor(error))));
                }
                Err(fault) => {
                    self.frames.pop();
                    return Ok(Event::Complete(Err(fault)));
                }
            }
        }
        Ok(Event::CheckStatus)
    }

    /// Evaluate one Rust operand while the host constructs the ordered argument list.
    /// A failure ends the request at the CALL instruction, including for a CONTINUE handler.
    pub fn evaluate_call_argument(
        &mut self, request: RequestId, index: usize, context: sql_scalar::TemporalContext<'_>,
    ) -> Result<Result<Value, Event>, ProtocolError> {
        let frame = self.current(request.frame)?;
        if frame.pending != Some(request) {
            return Err(ProtocolError::WrongReply);
        }
        let Instruction::OrderedCall { bindings, .. } = &frame.program.instructions[frame.next] else {
            return Err(ProtocolError::WrongReply);
        };
        let expression = *bindings.get(index).ok_or(ProtocolError::InvalidInputCount)?;
        match frame.program.expressions.evaluate_with_context(expression, &frame.locals, context) {
            Ok(value) => Ok(Ok(value)),
            Err(error) => {
                frame.ordinal = frame.ordinal.checked_add(1).ok_or(ProtocolError::IdentifierExhausted)?;
                frame.pending = None;
                if conditions::scalar_condition(error).is_some_and(|condition| frame.handle(condition, false).is_ok()) {
                    return Ok(Err(Event::HandlerBoundary));
                }
                self.frames.pop();
                Ok(Err(Event::Complete(Err(Fault::Scalar(error)))))
            }
        }
    }

    pub fn resume(
        &mut self,
        request: RequestId,
        result: SqlReply,
        warnings: WarningWindow,
    ) -> Result<Option<Event>, ProtocolError> {
        let frame = self.current(request.frame)?;
        if frame.pending != Some(request) {
            return Err(ProtocolError::WrongReply);
        }
        let (outputs, cursor, session_read) = match &frame.program.instructions[frame.next] {
            Instruction::Sql { outputs, .. } | Instruction::OrderedCall { outputs, .. } => {
                (outputs.as_ref(), None, false)
            }
            Instruction::CachedSessionRead { output, .. } => {
                (std::slice::from_ref(output), None, true)
            }
            Instruction::Cursor {
                outputs,
                slot,
                action,
                ..
            } => (outputs.as_ref(), Some((*slot, *action)), false),
            _ => unreachable!("only host effects can issue a request"),
        };
        if matches!(&result, SqlReply::Values(values) | SqlReply::Warnings {values, ..}
            if values.len() != outputs.len())
            || matches!(&result, SqlReply::Failure { written, .. } if written.len() > outputs.len())
        {
            return Err(ProtocolError::InvalidOutputCount);
        }
        frame.ordinal = frame
            .ordinal
            .checked_add(1)
            .ok_or(ProtocolError::IdentifierExhausted)?;
        frame.pending = None;
        Frame::prune_warnings(&mut frame.deferred_warnings, warnings);
        if matches!(&result, SqlReply::Values(_) | SqlReply::Warnings { .. }) {
            if let Some((slot, action)) = cursor {
                match action {
                    CursorAction::Open => frame.open_cursors[slot] = true,
                    CursorAction::Close => frame.open_cursors[slot] = false,
                    CursorAction::Fetch => {}
                }
            }
        }
        match result {
            SqlReply::Values(values) => {
                for (&slot, value) in outputs.iter().zip(values) {
                    frame.locals[slot] = value;
                }
                if session_read {
                    frame.session_reads.push(frame.next);
                }
            }
            SqlReply::Warnings { values, conditions } => {
                for (&slot, value) in outputs.iter().zip(values) {
                    frame.locals[slot] = value;
                }
                if let Some(scope) = frame.program.warning_scope(frame.next) {
                    let first = warnings.total.saturating_sub(conditions.len() as u32);
                    frame.deferred_warnings.extend(
                        conditions.into_iter().enumerate().map(|(index, condition)| DeferredWarning {
                            scope,
                            ordinal: first.saturating_add(index as u32),
                            condition,
                        }),
                    );
                } else {
                    for condition in conditions {
                        if frame.handle(condition, false).is_ok() {
                            return Ok(Some(Event::HandlerBoundary));
                        }
                    }
                }
            }
            SqlReply::Unchanged(condition) => {
                if condition.is_some_and(|condition| frame.handle(condition, false).is_ok()) {
                    return Ok(Some(Event::HandlerBoundary));
                }
            }
            SqlReply::Failure { condition, written } => {
                for (&slot, value) in outputs.iter().zip(written) {
                    frame.locals[slot] = value;
                }
                if let Err(unhandled) = frame.handle(condition, false) {
                    self.frames.pop();
                    return Ok(Some(Event::Complete(Err(Fault::Sql(unhandled)))));
                }
                return Ok(Some(Event::HandlerBoundary));
            }
        }
        frame.next += 1;
        Ok(None)
    }

    pub fn prune_warnings(&mut self, id: FrameId, window: WarningWindow) -> Result<(), ProtocolError> {
        let frame = self.current(id)?;
        Frame::prune_warnings(&mut frame.deferred_warnings, window);
        Ok(())
    }

    pub fn cancel(&mut self, id: FrameId) -> Result<Event, ProtocolError> {
        self.current(id)?;
        self.frames.pop();
        Ok(Event::Complete(Err(Fault::Cancelled)))
    }

    pub fn capture_handler_warning_count(&mut self, id: FrameId, count: u32) -> Result<StackedDiagnostics<'_>, ProtocolError> {
        let frame = self.current(id)?;
        let handler = frame.handlers.last_mut().filter(|_| frame.pending.is_none())
            .ok_or(ProtocolError::WrongReply)?;
        handler.warning_count = count;
        Ok(handler.diagnostics())
    }

    pub fn stacked_diagnostics(&self, request: RequestId) -> Result<Option<StackedDiagnostics<'_>>, ProtocolError> {
        let frame = self.frames.last().filter(|frame| frame.id == request.frame)
            .ok_or(ProtocolError::InvalidFrame)?;
        if frame.pending != Some(request) {
            return Err(ProtocolError::WrongReply);
        }
        Ok(frame.handlers.last().map(ActiveHandler::diagnostics))
    }

    fn current(&mut self, id: FrameId) -> Result<&mut Frame, ProtocolError> {
        self.frames
            .last_mut()
            .filter(|frame| frame.id == id)
            .ok_or(ProtocolError::InvalidFrame)
    }
}

#[cfg(not(test))]
mod bridge;

#[cfg(test)]
mod tests;
