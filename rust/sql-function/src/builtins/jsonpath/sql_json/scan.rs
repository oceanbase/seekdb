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

//! Resume a JSON path at the next sibling. Only branching steps
//! need a frame. All positions refer to the two immutable input images.
use super::*;
use pg::{
    jsonb::Position,
    jsonpath::program::{RangePosition, StepPosition},
};

pub(super) struct Scan {
    doc: ScalarValue,
    path: ScalarValue,
    cursor: Cursor,
}

struct Cursor {
    position: Option<Position>,
    branches: Vec<Branch>,
    state: State,
    tz: bool,
}

enum State {
    New,
    Walking,
    Elements(Position, std::ops::Range<usize>),
}

struct Branch {
    container: Position,
    indices: std::ops::Range<usize>,
    remaining: Option<RangePosition>,
    steps: StepPosition,
    unwrap: bool,
    singleton: bool,
    tail: Tail,
}

// A branch can finish at its child or need more path evaluation. For a
// final scalar comparison, keep the literal in the original program.
enum Tail {
    Emit,
    Compare {
        op: &'static str,
        fields: FilterInput,
        literal: std::ops::Range<usize>,
    },
    Walk,
}

// Keep short member chains in the space previously occupied by an
// optional program position. Longer paths still use the checked walker.
enum FilterInput {
    Current,
    Fields {
        keys: [std::ops::Range<u32>; 2],
        len: u8,
    },
    Chain(StepPosition),
}

impl FilterInput {
    #[inline]
    fn project<'a>(&self, mut node: Document<'a>, code: &[u8]) -> Result<Option<Document<'a>>> {
        match self {
            Self::Current => {}
            Self::Fields { keys, len } => {
                for key in &keys[..*len as usize] {
                    let name = code
                        .get(key.start as usize..key.end as usize)
                        .ok_or(Error::InvalidProgram)?;
                    let Some(value) = node.member(name).map_err(invalid)? else {
                        return Ok(None);
                    };
                    node = value;
                }
            }
            Self::Chain(position) => {
                let steps = position.resume(code).map_err(invalid)?;
                let Some(Projection::Single(value)) = walk::project(node, Some(steps), 1)? else {
                    return Ok(None);
                };
                node = value;
            }
        }
        Ok(Some(node))
    }
}

impl Tail {
    fn read(steps: Steps<'_>, code: &[u8]) -> Result<Self> {
        let Some((step, rest)) = steps.split_first().map_err(invalid)? else {
            return Ok(Self::Emit);
        };
        let Access::Filter(test) = step else {
            return Ok(Self::Walk);
        };
        if rest.split_first().map_err(invalid)?.is_some() {
            return Ok(Self::Walk);
        }
        let Op::Binary(op @ ("==" | "!=" | "<" | "<=" | ">" | ">="), a, b) =
            test.read().map_err(invalid)?
        else {
            return Ok(Self::Walk);
        };
        let Op::Literal(raw) = b.read().map_err(invalid)? else {
            return Ok(Self::Walk);
        };
        let fields = match a.read().map_err(invalid)? {
            Op::Current => FilterInput::Current,
            Op::Chain(base, steps) if matches!(base.read().map_err(invalid)?, Op::Current) => {
                let mut keys = [0..0, 0..0];
                let mut len = 0;
                let mut rest = steps;
                while let Some((step, tail)) = rest.split_first().map_err(invalid)? {
                    let Access::Field(key) = step else {
                        return Ok(Self::Walk);
                    };
                    if let Some(slot) = keys.get_mut(len) {
                        let span = code
                            .subslice_range(key.as_bytes())
                            .ok_or(Error::InvalidProgram)?;
                        let Ok(end) = u32::try_from(span.end) else {
                            return Ok(Self::Walk);
                        };
                        *slot = span.start as u32..end;
                    }
                    len += 1;
                    rest = tail;
                }
                if len <= keys.len() {
                    FilterInput::Fields {
                        keys,
                        len: len as u8,
                    }
                } else {
                    FilterInput::Chain(steps.position(code).map_err(invalid)?)
                }
            }
            _ => return Ok(Self::Walk),
        };
        Ok(Self::Compare {
            op,
            fields,
            literal: code
                .subslice_range(raw.as_bytes())
                .ok_or(Error::InvalidProgram)?
                .into(),
        })
    }
}

// Only a literal comparison against the current item or a short
// member chain is safe here. An arbitrary predicate could raise an
// error on a later sibling even after the first match.
fn first_branch(
    array: Document<'_>, steps: Steps<'_>, data: &[u8], code: &[u8],
) -> Result<Option<Branch>> {
    let branch = Branch::new(array, steps, data, code, None, false)?;
    if !matches!(
        branch.tail,
        Tail::Compare {
            fields: FilterInput::Current | FilterInput::Fields { .. },
            ..
        }
    ) {
        return Ok(None);
    }

    Ok(Some(branch))
}

pub(super) fn first_match<'a>(
    array: Document<'a>, steps: Steps<'_>, data: &[u8], code: &[u8], ctx: FunctionContext<'_>,
) -> Result<Option<Lookup<'a>>> {
    let Some(mut branch) = first_branch(array, steps, data, code)? else {
        return Ok(None);
    };
    Ok(match branch.next_terminal(array, code, ctx)? {
        Some(node) => Some(Lookup::Found(node)),
        None if branch.indices.is_empty() => Some(Lookup::Empty),
        // A mixed-type prefix needs the ordinary interpreter.
        None => None,
    })
}

pub(in crate::builtins::jsonpath) fn first_filtered<'a>(
    exec: &Execution<'a>,
    array: Document<'a>,
    steps: Steps<'a>,
    data: &[u8],
    code: &[u8],
    exists: bool,
) -> Result<Option<ScalarValue>> {
    if !exec.lax {
        return Ok(None);
    }
    let Some(mut branch) = first_branch(array, steps, data, code)? else {
        return Ok(None);
    };
    let mut result = if exists {
        ScalarValue::boolean(false)
    } else {
        ScalarValue::NULL
    };
    let mut emit = |item: Item<'_>| {
        result = if exists {
            ScalarValue::boolean(true)
        } else {
            first_output(&item, &mut exec.reserve(0)?)?
        };
        Ok(true)
    };
    while let Some(child) = branch.next_child(array, code, exec)? {
        match child {
            Child::Matched(node) => {
                emit(Item::from_node(node)?)?;
                break;
            }
            Child::Evaluate(node) => {
                // Mixed types and nested arrays need the visitor at this
                // exact child. Resume the same branch if it did not match.
                if exec.walk(
                    Item::from_node(node)?,
                    steps,
                    Scope::default(),
                    &mut emit,
                    true,
                )? {
                    break;
                }
            }
        }
    }
    Ok(Some(result))
}

// Only the terminal scalar comparison consumes a sibling without
// invoking the interpreter. Restart on a mixed input before publishing
// any rows. The comparison cannot run SQL or change path state.
pub(in crate::builtins::jsonpath) fn filtered_array(
    exec: &Execution<'_>,
    array: Document<'_>,
    steps: Steps<'_>,
    data: &[u8],
    code: &[u8],
) -> Result<Option<ScalarValue>> {
    if !exec.lax {
        return Ok(None);
    }
    let mut branch = Branch::new(array, steps, data, code, None, false)?;
    if !matches!(branch.tail, Tail::Compare { .. }) {
        return Ok(None);
    }
    let mut indices = Vec::new();
    let mut held = exec.reserve(0)?;
    let stopped = branch.scan_matches(array, code, exec.context, |index, _| {
        if exec.available.get() < size_of::<u32>() {
            return Ok(true);
        }
        held.add(size_of::<u32>())?;
        indices.push(index as u32);
        Ok(false)
    })?;
    if stopped || !branch.indices.is_empty() {
        return Ok(None);
    }
    let bytes = array
        .select_elements(&indices, exec.available.get())
        .map_err(invalid)?;
    bytes
        .map(|b| Ok(ScalarValue::from_json_storage(Oid::JSONB, b)?))
        .transpose()
}

enum Child<'a> {
    Matched(Document<'a>),
    Evaluate(Document<'a>),
}

impl Branch {
    fn new(
        node: Document<'_>,
        steps: Steps<'_>,
        data: &[u8],
        code: &[u8],
        ranges: Option<RangePosition>,
        implicit: bool,
    ) -> Result<Self> {
        Ok(Self {
            container: node.position(data).map_err(invalid)?,
            indices: if ranges.is_some() {
                0..0
            } else {
                0..node.count()
            },
            remaining: ranges,
            singleton: ranges.is_some() && node.kind() != "array",
            tail: Tail::read(steps, code)?,
            steps: steps.position(code).map_err(invalid)?,
            unwrap: !implicit,
        })
    }

    fn has_terminal(&self) -> bool {
        !self.indices.is_empty() && !matches!(self.tail, Tail::Walk)
    }

    // Only consume a sibling here when its result is known. Mixed types
    // and containers resume at the original step with the same index.
    #[inline]
    fn next_terminal<'a>(
        &mut self,
        parent: Document<'a>,
        code: &[u8],
        ctx: FunctionContext<'_>,
    ) -> Result<Option<Document<'a>>> {
        if !self.has_terminal() {
            return Ok(None);
        }
        if matches!(self.tail, Tail::Emit) {
            return self.take_child(parent).map(Some);
        }
        let mut found = None;
        self.scan_matches(parent, code, ctx, |_, child| {
            found = Some(child);
            Ok(true)
        })?;
        Ok(found)
    }

    // Resolve the literal once per scan. A consumer can stop at its first
    // match or consume the entire homogeneous prefix in one call.
    #[inline]
    fn scan_matches<'a>(
        &mut self,
        parent: Document<'a>,
        code: &[u8],
        ctx: FunctionContext<'_>,
        mut emit: impl FnMut(usize, Document<'a>) -> Result<bool>,
    ) -> Result<bool> {
        let Tail::Compare {
            op,
            fields,
            literal,
        } = &self.tail
        else {
            return Err(Error::InvalidProgram);
        };
        let rhs = charset::decode_utf8(code.get(literal.clone()).ok_or(Error::InvalidProgram)?)
            .map_err(|_| Error::InvalidText)?;
        let kind = Item::new(rhs).kind();
        let integer = pg::jsonb::UnsignedInteger::read(rhs.as_bytes());
        let key = match fields {
            FilterInput::Fields { keys, len: 1 } => {
                let span = &keys[0];
                Some(
                    code.get(span.start as usize..span.end as usize)
                        .ok_or(Error::InvalidProgram)?,
                )
            }
            _ => None,
        };
        while !self.indices.is_empty() {
            let index = self.indices.start;
            let child = self.child(parent, index)?;
            // Match the depth of Execution::test_op. Only consume a
            // proven scalar comparison. A miss or lax array expansion
            // must resume at this child, not at its following sibling.
            let value = match key {
                Some(name) => child.member(name).map_err(invalid)?,
                None => fields.project(child, code)?,
            };
            let Some(value) = value else { break };
            let matched = if let Some((a, b)) =
                integer.and_then(|b| value.unsigned_integer().map(|a| (a, b)))
            {
                predicate::matches_order(op, a.cmp(&b))
            } else {
                if value.kind() != kind {
                    break;
                }
                let lhs = value
                    .scalar()
                    .map_err(invalid)?
                    .ok_or(Error::InvalidProgram)?;
                predicate::compare_scalars(op, lhs, rhs)?
            };
            self.indices.start += 1;
            if matched && emit(index, child)? {
                return Ok(true);
            }
            if index.is_multiple_of(64) {
                ctx.control.check()?;
            }
        }
        Ok(false)
    }

    fn next_child<'a>(
        &mut self,
        parent: Document<'a>,
        code: &[u8],
        exec: &Execution<'_>,
    ) -> Result<Option<Child<'a>>> {
        loop {
            if let Some(child) = self.next_terminal(parent, code, exec.context)? {
                return Ok(Some(Child::Matched(child)));
            }
            if !self.indices.is_empty() {
                return self.take_child(parent).map(Child::Evaluate).map(Some);
            }
            let Some(pos) = self.remaining else {
                return Ok(None);
            };
            exec.check()?;
            let mut ranges = pos.resume(code).map_err(invalid)?;
            let (start, end) = ranges
                .next()
                .ok_or(Error::InvalidProgram)?
                .map_err(invalid)?;
            let len = if self.singleton { 1 } else { parent.count() };
            self.indices = exec.selection(start, end, len, Scope::default())?;
            self.remaining = ranges.position(code).map_err(invalid)?;
        }
    }

    fn take_child<'a>(&mut self, parent: Document<'a>) -> Result<Document<'a>> {
        let index = self.indices.next().ok_or(Error::InvalidProgram)?;
        self.child(parent, index)
    }

    fn child<'a>(&self, parent: Document<'a>, index: usize) -> Result<Document<'a>> {
        // A lax subscript treats a non-array as a one-element array.
        if self.singleton {
            Ok(parent)
        } else {
            parent.child(index).map_err(invalid)
        }
    }
}

fn packed(value: &ScalarValue, oid: Oid, data: Cow<'_, [u8]>) -> Result<ScalarValue> {
    Ok(match data {
        Cow::Borrowed(_) => value.clone(),
        Cow::Owned(bytes) => ScalarValue::from_json_storage(oid, bytes)?,
    })
}

// An undefined variable can be reached only on a later row (short-circuit
// boolean expressions). Keep such filters on the complete visitor, which
// decides whether the variable is actually used.
fn bound(expr: Node<'_>, input: JsonPathInput<'_>, depth: usize) -> Result<bool> {
    if depth >= 128 {
        return Ok(false);
    }
    let child = |node| bound(node, input, depth + 1);
    Ok(match expr.read().map_err(invalid)? {
        Op::Root | Op::Current | Op::Literal(_) | Op::Last => true,
        Op::Variable(name) => {
            if let Some(bytes) = input.vars.and_then(|v| v.packed_json(Oid::JSONB)) {
                Document::root(bytes)
                    .and_then(|node| node.get(pg::Subscript::Field(name)))
                    .map_err(invalid)?
                    .is_some()
            } else {
                input.passing.iter().any(|(key, _)| key == name)
            }
        }
        Op::Unary(_, arg) | Op::Regex(arg, ..) => child(arg)?,
        Op::Binary(_, left, right) => child(left)? && child(right)?,
        Op::Chain(base, mut steps) => {
            while let Some((step, tail)) = steps.split_first().map_err(invalid)? {
                match step {
                    Access::Filter(predicate) if !child(predicate)? => return Ok(false),
                    Access::Index(ranges) => {
                        for range in ranges {
                            let (start, end) = range.map_err(invalid)?;
                            if !child(start)? || !end.map(child).transpose()?.unwrap_or(true) {
                                return Ok(false);
                            }
                        }
                    }
                    _ => {}
                }
                steps = tail;
            }
            child(base)?
        }
    })
}

// Only accept bounds known to be numeric and in range before the first
// pull. A later error in a dynamic bound must still be visible under LIMIT.
fn static_ranges(ranges: Ranges<'_>, ctx: FunctionContext<'_>) -> Result<bool> {
    for range in ranges {
        ctx.control.check()?;
        let (start, end) = range.map_err(invalid)?;
        for bound in std::iter::once(start).chain(end) {
            match bound.read().map_err(invalid)? {
                Op::Last => {}
                Op::Literal(s) if s.parse::<i32>().is_ok() => {}
                _ => return Ok(false),
            }
        }
    }
    Ok(true)
}

impl Scan {
    pub(super) fn open(
        input: JsonPathInput<'_>,
        strict: bool,
        tz: bool,
        ctx: FunctionContext<'_>,
    ) -> Result<Option<Self>> {
        let code = input.path.json_storage(Oid::JSONPATH)?;
        if code.len() > ctx.control.memory_budget_bytes() {
            return Err(fail(SqlState::OUT_OF_MEMORY, "query memory limit exceeded"));
        }
        let path = Program::read(&code).map_err(invalid)?;
        // Keep error-producing strict paths and generated objects on the
        // complete visitor so that LIMIT cannot hide a later error.
        if path.needs_ids || (!path.lax && strict) {
            return Ok(None);
        }
        let Op::Chain(base, steps) = path.expr.read().map_err(invalid)? else {
            return Ok(None);
        };
        if !matches!(base.read().map_err(invalid)?, Op::Root) {
            return Ok(None);
        }
        let projection = match input.projection_root()? {
            Some(root) => walk::project(root, Some(steps), 0)?,
            None => None,
        };
        let elements = match projection {
            // A terminal wildcard over an actual array requires no stack.
            Some(Projection::Elements(node)) => Some(node),
            _ if Self::streamable(steps, path.lax, input, ctx)? => None,
            _ => return Ok(None),
        };
        let data = input.doc.json_storage(Oid::JSONB)?;
        let state = match elements {
            Some(node) => State::Elements(node.position(&data).map_err(invalid)?, 0..node.count()),
            None => State::New,
        };
        Ok(Some(Self {
            doc: packed(input.doc, Oid::JSONB, data)?,
            path: packed(input.path, Oid::JSONPATH, code)?,
            cursor: Cursor {
                position: input.position,
                branches: Vec::new(),
                state,
                tz,
            },
        }))
    }

    // A table can keep the array position and release the path as soon as
    // it proves the terminal wildcard. Keep the same path budget on resume.
    pub(super) fn into_documents(self) -> Result<JsonDocuments> {
        let State::Elements(position, indices) = self.cursor.state else {
            return Ok(JsonDocuments(Source::Scan(Box::new(self))));
        };
        let code_len = self
            .path
            .packed_json(Oid::JSONPATH)
            .ok_or(Error::InvalidProgram)?
            .len();
        let parent = JsonTableItem {
            doc: self.doc,
            position: Some(position),
        };
        Ok(JsonDocuments(Source::Elements {
            parent,
            indices,
            code_len,
        }))
    }

    fn streamable(
        mut steps: Steps<'_>,
        lax: bool,
        input: JsonPathInput<'_>,
        ctx: FunctionContext<'_>,
    ) -> Result<bool> {
        let mut depth = 0;
        while let Some((step, tail)) = steps.split_first().map_err(invalid)? {
            match step {
                // In strict mode an error after a successful match can
                // invalidate every earlier match. Only fan out at the end.
                Access::Elements | Access::Fields
                    if !lax && tail.split_first().map_err(invalid)?.is_some() =>
                {
                    return Ok(false)
                }
                Access::Field(_) | Access::Fields | Access::Elements => {}
                Access::Filter(test) if bound(test, input, 0)? => {}
                Access::Index(ranges) if lax && static_ranges(ranges, ctx)? => {}
                _ => return Ok(false),
            }
            depth += 1;
            if depth > MAX_DIRECT_STEPS {
                return Ok(false);
            }
            steps = tail;
        }
        Ok(true)
    }

    #[inline]
    pub(super) fn next(
        &mut self,
        vars: &JsonVariables,
        ctx: FunctionContext<'_>,
    ) -> Result<Option<(&ScalarValue, Document<'_>)>> {
        // The row source checks at pull boundaries. Long-running filters
        // and branches also check while advancing without a match.
        if matches!(self.cursor.state, State::Walking) && self.cursor.branches.is_empty() {
            return Ok(None);
        }
        let data = self
            .doc
            .packed_json(Oid::JSONB)
            .ok_or(Error::InvalidProgram)?;
        let code = self
            .path
            .packed_json(Oid::JSONPATH)
            .ok_or(Error::InvalidProgram)?;
        Ok(self
            .cursor
            .next(data, code, vars, ctx)?
            .map(|node| (&self.doc, node)))
    }
}

impl Cursor {
    #[inline]
    fn next<'a>(
        &mut self,
        data: &'a [u8],
        code: &[u8],
        vars: &JsonVariables,
        ctx: FunctionContext<'_>,
    ) -> Result<Option<Document<'a>>> {
        let budget = ctx
            .control
            .memory_budget_bytes()
            .checked_sub(code.len())
            .ok_or_else(|| fail(SqlState::OUT_OF_MEMORY, "query memory limit exceeded"))?;
        if let State::Elements(pos, indices) = &mut self.state {
            let Some(i) = indices.next() else {
                return Ok(None);
            };
            let node = pos
                .resume(data)
                .and_then(|array| array.child(i))
                .map_err(invalid)?;
            return Ok(Some(node));
        }
        let retained = self.branches.capacity() * size_of::<Branch>();
        // Between pulls an active terminal branch can continue without
        // reopening the interpreter. New branches use the same matcher.
        if let Some(branch) = self
            .branches
            .last_mut()
            .filter(|b| retained <= budget && b.has_terminal())
        {
            let parent = branch.container.resume(data).map_err(invalid)?;
            if let Some(child) = branch.next_terminal(parent, code, ctx)? {
                return Ok(Some(child));
            }
        }
        self.resume(data, code, vars, ctx, budget)
    }

    // Keep interpreter setup off the per-element stack for a terminal
    // wildcard or range. Only a new branch needs an execution context.
    fn resume<'a>(
        &mut self,
        data: &'a [u8],
        code: &[u8],
        vars: &JsonVariables,
        ctx: FunctionContext<'_>,
        budget: usize,
    ) -> Result<Option<Document<'a>>> {
        let retained = self.branches.capacity() * size_of::<Branch>();
        let path = Program::read(code).map_err(invalid)?;
        let variables = vars
            .object
            .as_ref()
            .map(|v| v.json_storage(Oid::JSONB))
            .transpose()?;
        let root = document_root(data, self.position)?;
        let exec = Execution::open(
            ctx,
            &path,
            root,
            variables.as_deref(),
            &vars.arguments,
            self.tz,
            budget,
        )?;
        let mut held = exec.reserve(retained)?;
        let mut current = if matches!(self.state, State::Walking) {
            None
        } else {
            self.state = State::Walking;
            let Op::Chain(_, steps) = path.expr.read().map_err(invalid)? else {
                return Err(Error::InvalidProgram);
            };
            Some((root, steps, true))
        };
        loop {
            exec.check()?;
            let (node, steps, unwrap) = if let Some(item) = current.take() {
                item
            } else {
                let Some(branch) = self.branches.last_mut() else {
                    return Ok(None);
                };
                let parent = branch.container.resume(data).map_err(invalid)?;
                let child = match branch.next_child(parent, code, &exec)? {
                    Some(Child::Matched(value)) => return Ok(Some(value)),
                    Some(Child::Evaluate(value)) => value,
                    None => {
                        self.branches.pop();
                        continue;
                    }
                };
                (
                    child,
                    branch.steps.resume(code).map_err(invalid)?,
                    branch.unwrap,
                )
            };
            let Some((step, tail)) = steps.split_first().map_err(invalid)? else {
                return Ok(Some(node));
            };
            let implicit = exec.unwrap_step(node.kind(), &step, unwrap);
            let ranges = match step {
                Access::Index(ranges) => ranges.position(code).map_err(invalid)?,
                _ => None,
            };
            if implicit
                || ranges.is_some()
                || matches!(
                    (&step, node.kind()),
                    (Access::Elements, "array") | (Access::Fields, "object")
                )
            {
                let next_steps = if implicit { steps } else { tail };
                let mut branch = Branch::new(node, next_steps, data, code, ranges, implicit)?;
                let Some(child) = branch.next_child(node, code, &exec)? else {
                    continue;
                };
                // A single index needs no continuation, even in deep chains.
                if !branch.indices.is_empty() || branch.remaining.is_some() {
                    if self.branches.len() == self.branches.capacity() {
                        let extra = self.branches.capacity().max(1);
                        held.add(extra * size_of::<Branch>())?;
                        self.branches.reserve_exact(extra);
                    }
                    self.branches.push(branch);
                }
                match child {
                    Child::Matched(value) => return Ok(Some(value)),
                    Child::Evaluate(value) => current = Some((value, next_steps, !implicit)),
                }
                continue;
            }
            let child = match step {
                Access::Field(key) => node.get(pg::Subscript::Field(key)).map_err(invalid)?,
                Access::Elements if path.lax => Some(node),
                Access::Fields | Access::Elements => None,
                Access::Filter(test) => {
                    let item = Item::from_node(node)?;
                    if exec.test(
                        test,
                        Scope {
                            current: Some(&item),
                            last: None,
                        },
                    )? != Some(true)
                    {
                        continue;
                    }
                    Some(node)
                }
                _ => return Err(Error::InvalidProgram),
            };
            if let Some(child) = child {
                current = Some((child, tail, true));
            } else if !path.lax {
                // No strict path admitted here can fail after emitting a row.
                self.branches.clear();
                return Ok(None);
            }
        }
    }
}
