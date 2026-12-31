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

//! Fixed-capacity wasm32 linear memory for the column calling convention.

use crate::Runtime;
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::{collections::BTreeMap, ops::Range, sync::Arc};
use wasmparser::{Parser, Payload};
use wasmtime::{
    Caller, ExternType, Linker, Memory, MemoryType, Module, Store, StoreLimits, StoreLimitsBuilder,
    TypedFunc,
};

const PAGE: usize = 65536;
const MEMORY_LIMIT: usize = 16 << 20;
const MAX_ROWS: usize = 1024;
const SLAB: usize = 4096;
const SECTION: &str = "sql-column-abi";
const FUEL: u64 = 1_000_000;
const MAX_FUEL: u64 = 64 * FUEL;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ColumnType {
    Float8,
    Bool,
    Text,
    Varchar,
    Bytea,
}

impl ColumnType {
    fn variable(self) -> bool {
        matches!(self, Self::Text | Self::Varchar | Self::Bytea)
    }

    fn encoding(self) -> u32 {
        match self {
            Self::Float8 => 1,
            Self::Bool => 2,
            Self::Text | Self::Varchar | Self::Bytea => 3,
        }
    }
}

#[derive(Clone, Copy)]
pub enum InputValue<'a> {
    Float8(f64),
    Bytes(&'a [u8]),
}

/// Inputs are borrowed only while sizing or filling the frame. Positions
/// are retained by the host for diagnostics and never enter guest memory.
pub trait BatchInput {
    fn rows(&self) -> usize;
    fn arity(&self) -> usize;
    fn position(&self, row: usize) -> usize;
    fn value(&self, row: usize, argument: usize, kind: ColumnType) -> Result<InputValue<'_>>;
    fn check(&self) -> Result<()>;
}

/// A movable, unpublished host allocation. Only this block and an owned
/// interruption probe cross into Store data for the duration of a call.
pub trait OutputBuffer: Send + 'static {
    fn append(&mut self, bytes: &[u8]) -> Result<()>;
}

pub enum FixedValue {
    Float8(f64),
    Bool(bool),
}

pub trait BatchOutput<B: OutputBuffer> {
    fn append(&mut self, value: Option<FixedValue>) -> Result<()>;
    fn begin_bytes(&mut self) -> Result<B>;
    fn commit_bytes(
        &mut self,
        buffer: B,
        lengths: &mut dyn Iterator<Item = Option<usize>>,
    ) -> Result<()>;
}

pub type Interrupt = Arc<dyn Fn() -> Result<()> + Send + Sync>;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Signature {
    arguments: Vec<ColumnType>,
    result: ColumnType,
    max_rows: usize,
    output_limit: usize,
    independent: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    base_bytes: usize,
    max_pages: usize,
    #[serde(deserialize_with = "signatures")]
    functions: BTreeMap<String, Signature>,
}

// A duplicate key must not silently replace a function's ordering contract.
fn signatures<'de, D: serde::Deserializer<'de>>(
    decoder: D,
) -> Result<BTreeMap<String, Signature>, D::Error> {
    struct Signatures;

    impl<'de> serde::de::Visitor<'de> for Signatures {
        type Value = BTreeMap<String, Signature>;

        fn expecting(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            out.write_str("a map of unique column ABI signatures")
        }

        fn visit_map<M: serde::de::MapAccess<'de>>(
            self,
            mut map: M,
        ) -> Result<Self::Value, M::Error> {
            let mut functions = BTreeMap::new();
            while let Some((name, signature)) = map.next_entry()? {
                if functions.insert(name, signature).is_some() {
                    return Err(serde::de::Error::custom("duplicate column ABI signature"));
                }
            }
            Ok(functions)
        }
    }

    decoder.deserialize_map(Signatures)
}

#[derive(Clone)]
pub(super) struct Compiled {
    module: Module,
    metadata: Arc<Manifest>,
    pages: Range<usize>,
}

impl Runtime {
    pub fn bind_batch<B: OutputBuffer>(
        &self,
        bytes: &[u8],
        export: &str,
        args: &[ColumnType],
        result: ColumnType,
        may_split: bool,
    ) -> Result<BatchExecution<B>> {
        let digest = Self::digest(bytes);
        let cached = self
            .modules
            .lock()
            .map_err(|_| anyhow::anyhow!("module cache poisoned"))?
            .iter()
            .find(|(key, _)| *key == digest)
            .map(|(_, module)| module.clone());
        let compiled = match cached {
            Some(module) => module,
            None => {
                ensure!(Parser::is_core_wasm(bytes), "expected a wasm32 core module");
                let compiled = Compiled::load(Module::from_binary(self.engine()?, bytes)?, bytes)?;
                let mut cache = self
                    .modules
                    .lock()
                    .map_err(|_| anyhow::anyhow!("module cache poisoned"))?;
                if cache.len() == 16 {
                    cache.pop_front();
                }
                cache.push_back((digest, compiled.clone()));
                compiled
            }
        };
        let signature = compiled
            .metadata
            .functions
            .get(export)
            .context("missing column ABI signature")?
            .clone();
        ensure!(
            signature.arguments == args && signature.result == result,
            "column ABI signature mismatch for {export}"
        );
        Ok(BatchExecution {
            compiled,
            export: export.to_owned(),
            signature,
            guest: None,
            may_split,
            stats: BatchStats::default(),
            failure: false,
        })
    }
}

impl Compiled {
    fn load(module: Module, bytes: &[u8]) -> Result<Self> {
        let mut metadata = None;
        for payload in Parser::new(0).parse_all(bytes) {
            match payload? {
                Payload::CustomSection(section) if section.name() == SECTION => {
                    ensure!(metadata.is_none(), "duplicate column ABI section");
                    metadata = Some(serde_json::from_slice::<Manifest>(section.data())?);
                }
                Payload::MemorySection(section) => {
                    ensure!(section.count() == 0, "column module defines its own memory");
                }
                _ => {}
            }
        }
        let metadata = Arc::new(metadata.context("missing column ABI section")?);
        ensure!(
            metadata.version == 1 && metadata.base_bytes <= MEMORY_LIMIT && metadata.max_pages > 0,
            "unsupported column ABI configuration"
        );
        ensure!(
            metadata.functions.values().all(|f| f.max_rows > 0
                && f.max_rows <= MAX_ROWS
                && f.output_limit <= MEMORY_LIMIT
                && (f.result.variable() || f.output_limit == 0)
                && f.arguments.iter().all(|t| *t != ColumnType::Bool)),
            "invalid column ABI function"
        );
        for export in metadata.functions.keys() {
            let ty = module.get_export(export).context("missing export")?;
            let ExternType::Func(ty) = ty else {
                bail!("export is not a function")
            };
            ensure!(
                ty.params().map(|ty| ty.is_i32()).eq([true, true])
                    && ty.results().map(|ty| ty.is_i32()).eq([true]),
                "incorrect machine signature for {export}"
            );
        }
        for export in module.exports() {
            if matches!(export.ty(), ExternType::Func(_)) {
                ensure!(
                    metadata.functions.contains_key(export.name()),
                    "missing column ABI signature for {}",
                    export.name()
                );
            }
        }
        let mut limits = None;
        let mut emits = false;
        for import in module.imports() {
            match (import.module(), import.name(), import.ty()) {
                ("env", "memory", ExternType::Memory(ty)) => {
                    ensure!(
                        limits.is_none()
                            && !ty.is_64()
                            && !ty.is_shared()
                            && ty.page_size() as usize == PAGE,
                        "expected one ordinary wasm32 memory"
                    );
                    let max_pages = metadata
                        .max_pages
                        .min(MEMORY_LIMIT / PAGE)
                        .min(ty.maximum().unwrap_or(u64::MAX) as usize);
                    ensure!(
                        ty.minimum() as usize <= max_pages,
                        "module memory minimum exceeds limit"
                    );
                    limits = Some(ty.minimum() as usize..max_pages + 1);
                }
                ("env", "emit", ExternType::Func(ty)) => {
                    ensure!(!emits, "duplicate emit import");
                    emits = true;
                    ensure!(
                        ty.params().map(|ty| ty.is_i32()).eq([true, true])
                            && ty.results().len() == 0,
                        "invalid emit signature"
                    );
                }
                _ => bail!("unexpected import {}.{}", import.module(), import.name()),
            }
        }
        let pages = limits.context("missing memory import")?;
        Ok(Self {
            module,
            metadata,
            pages,
        })
    }
}

#[derive(Clone)]
struct Column {
    kind: ColumnType,
    values: Range<usize>,
    offsets: Range<usize>,
    validity: Range<usize>,
}

struct Frame {
    rows: usize,
    start: usize,
    end: usize,
    header: Vec<u8>,
    columns: Vec<Column>,
}

fn align(bytes: usize) -> Result<usize> {
    bytes
        .checked_next_multiple_of(64)
        .context("WASM frame byte size overflow")
}

fn allocate(end: &mut usize, len: usize) -> Result<Range<usize>> {
    let start = *end;
    *end = start
        .checked_add(align(len)?)
        .context("WASM frame byte size overflow")?;
    Ok(start..start + len)
}

/// The prefix planner and frame encoder must use the same alignments. The
/// planner visits the ranges without allocating descriptors or a header.
struct Layout {
    start: usize,
    end: usize,
    header_bytes: usize,
}

impl Layout {
    fn visit(
        rows: usize,
        widths: &[usize],
        signature: &Signature,
        base: usize,
        mut visit: impl FnMut(Column),
    ) -> Result<Self> {
        let descriptors = signature
            .arguments
            .len()
            .checked_add(1)
            .context("too many columns")?;
        let start = align(base)?;
        let header_bytes = descriptors
            .checked_add(1)
            .and_then(|count| count.checked_mul(32))
            .context("header overflow")?;
        let mut end = start;
        allocate(&mut end, header_bytes)?;
        for (index, kind) in signature
            .arguments
            .iter()
            .chain([&signature.result])
            .copied()
            .enumerate()
        {
            let result = index == descriptors - 1;
            let bytes = match kind {
                ColumnType::Float8 => 8 * rows,
                ColumnType::Bool => rows.div_ceil(8),
                _ if result => SLAB,
                _ => widths[index],
            };
            visit(Column {
                kind,
                values: allocate(&mut end, bytes)?,
                offsets: allocate(&mut end, if kind.variable() { 4 * (rows + 1) } else { 0 })?,
                validity: allocate(&mut end, if result { rows.div_ceil(8) } else { 0 })?,
            });
        }
        Ok(Self {
            start,
            end,
            header_bytes,
        })
    }
}

impl Frame {
    fn new(rows: usize, widths: &[usize], signature: &Signature, base: usize) -> Result<Self> {
        let mut columns = Vec::new();
        columns.try_reserve_exact(signature.arguments.len() + 1)?;
        let Layout {
            start,
            end,
            header_bytes,
        } = Layout::visit(rows, widths, signature, base, |column| columns.push(column))?;
        let descriptors = columns.len();
        ensure!(end <= MEMORY_LIMIT, "input exceeds WASM memory limit");
        let mut header = Vec::new();
        header.try_reserve_exact(header_bytes)?;
        for value in [
            1,
            descriptors as u32 - 1,
            rows as u32,
            (end - start) as u32,
            0,
            0,
            0,
            0,
        ] {
            header.extend_from_slice(&value.to_le_bytes());
        }
        for column in &columns {
            header.extend_from_slice(&column.kind.encoding().to_le_bytes());
            for range in [&column.values, &column.offsets, &column.validity] {
                header.extend_from_slice(
                    &(if range.is_empty() {
                        0
                    } else {
                        range.start as u32
                    })
                    .to_le_bytes(),
                );
                header.extend_from_slice(&(range.len() as u32).to_le_bytes());
            }
            header.extend_from_slice(&[0; 4]);
        }
        Ok(Self {
            rows,
            start,
            end,
            header,
            columns,
        })
    }

    fn write(&self, memory: &mut [u8], input: &impl BatchInput, start: usize) -> Result<()> {
        memory[self.start..].fill(0);
        memory[self.start..][..self.header.len()].copy_from_slice(&self.header);
        for (index, column) in self.columns[..self.columns.len() - 1].iter().enumerate() {
            let mut used = 0usize;
            for row in 0..self.rows {
                match input.value(start + row, index, column.kind)? {
                    InputValue::Float8(value) if column.kind == ColumnType::Float8 => {
                        memory[column.values.start + row * 8..][..8]
                            .copy_from_slice(&value.to_le_bytes());
                    }
                    InputValue::Bytes(value) if column.kind.variable() => {
                        let end = used
                            .checked_add(value.len())
                            .context("input size overflow")?;
                        memory[column.values.clone()]
                            .get_mut(used..end)
                            .context("input grew after sizing")?
                            .copy_from_slice(value);
                        used = end;
                        memory[column.offsets.start + (row + 1) * 4..][..4]
                            .copy_from_slice(&(used as u32).to_le_bytes());
                    }
                    _ => bail!("argument mismatch"),
                }
            }
            ensure!(
                !column.kind.variable() || used == column.values.len(),
                "input changed after sizing"
            );
        }
        Ok(())
    }

    fn recover<B: OutputBuffer>(
        &self,
        memory: &[u8],
        emitted: usize,
        block: Option<B>,
        output: &mut impl BatchOutput<B>,
    ) -> Result<()> {
        ensure!(
            memory[self.start..][..self.header.len()] == self.header,
            "guest modified descriptors"
        );
        let column = self.columns.last().unwrap();
        let bits = &memory[column.validity.clone()];
        let value = &memory[column.values.clone()];
        let unused_bits = self.rows % 8;
        if unused_bits != 0 {
            ensure!(
                bits.last().unwrap() >> unused_bits == 0,
                "invalid validity bits"
            );
            if column.kind == ColumnType::Bool {
                ensure!(
                    value.last().unwrap() >> unused_bits == 0,
                    "invalid Boolean bits"
                );
            }
        }
        let offsets = &memory[column.offsets.clone()];
        let offset = |index: usize| {
            u32::from_le_bytes(offsets[index * 4..][..4].try_into().unwrap()) as usize
        };
        let valid = |index: usize| bits[index / 8] & (1 << (index % 8)) != 0;
        if column.kind.variable() {
            ensure!(
                offset(0) == 0 && offset(self.rows) == emitted,
                "invalid byte result length"
            );
            for index in 0..self.rows {
                ensure!(
                    offset(index) <= offset(index + 1),
                    "invalid byte result offsets"
                );
                ensure!(
                    valid(index) || offset(index) == offset(index + 1),
                    "null result spans bytes"
                );
            }
            let mut lengths =
                (0..self.rows).map(|index| valid(index).then(|| offset(index + 1) - offset(index)));
            output.commit_bytes(block.context("missing output block")?, &mut lengths)?;
        } else {
            for index in 0..self.rows {
                let cell = valid(index).then(|| match column.kind {
                    ColumnType::Float8 => FixedValue::Float8(f64::from_le_bytes(
                        value[index * 8..][..8].try_into().unwrap(),
                    )),
                    _ => FixedValue::Bool(value[index / 8] & (1 << (index % 8)) != 0),
                });
                output.append(cell)?;
            }
        }
        Ok(())
    }
}

struct State<B> {
    limits: StoreLimits,
    memory: Option<Memory>,
    emit: Option<Range<usize>>,
    bytes: Option<B>,
    emitted: usize,
    limit: usize,
    interrupt: Option<Interrupt>,
    failure: Option<anyhow::Error>,
}

fn emit<B: OutputBuffer>(mut caller: Caller<'_, State<B>>, offset: u32, length: u32) -> Result<()> {
    let memory = caller.data().memory.context("no linear memory")?;
    let (memory, state) = memory.data_and_store_mut(&mut caller);
    let region = state
        .emit
        .as_ref()
        .context("emit outside a variable result")?;
    let start = offset as usize;
    let len = length as usize;
    let end = start.checked_add(len).context("result span overflow")?;
    ensure!(
        len > 0 && start >= region.start && end <= region.end,
        "emit outside declared result area"
    );
    ensure!(
        len <= state.limit - state.emitted,
        "result byte limit exceeded"
    );
    let check = state.interrupt.as_ref().context("emit outside a call")?;
    let block = state.bytes.as_mut().context("no output block")?;
    if let Err(error) = check().and_then(|_| block.append(&memory[start..end])) {
        state.failure = Some(error);
        bail!("host rejected output");
    }
    state.emitted += len;
    Ok(())
}

struct Guest<B: OutputBuffer> {
    pages: usize,
    store: Store<State<B>>,
    memory: Memory,
    call: TypedFunc<(u32, u32), u32>,
}

impl<B: OutputBuffer> Guest<B> {
    fn new(compiled: &Compiled, export: &str, pages: usize) -> Result<Self> {
        let engine = compiled.module.engine();
        let limits = StoreLimitsBuilder::new()
            .memory_size(MEMORY_LIMIT)
            .memories(1)
            .instances(1)
            .tables(4)
            .table_elements(16384)
            .build();
        let mut store = Store::new(
            engine,
            State {
                limits,
                memory: None,
                emit: None,
                bytes: None,
                emitted: 0,
                failure: None,
                interrupt: None,
                limit: 0,
            },
        );
        store.limiter(|state| &mut state.limits);
        store.set_fuel(FUEL)?;
        let memory = Memory::new(
            &mut store,
            MemoryType::new(pages as u32, Some(pages as u32))?,
        )?;
        store.data_mut().memory = Some(memory);
        let mut linker = Linker::new(engine);
        linker.define(&store, "env", "memory", memory)?;
        linker.func_wrap(
            "env",
            "emit",
            |caller: Caller<'_, State<B>>, offset: u32, length: u32| {
                emit(caller, offset, length).map_err(wasmtime::Error::from_anyhow)
            },
        )?;
        let instance = linker.instantiate(&mut store, &compiled.module)?;
        let call = instance.get_typed_func(&mut store, export)?;
        Ok(Self {
            pages,
            store,
            memory,
            call,
        })
    }

    fn invoke(
        &mut self,
        input: &impl BatchInput,
        output: &mut impl BatchOutput<B>,
        frame: Frame,
        first: usize,
        budget: &mut CallBudget,
        stats: &mut BatchStats,
        interrupt: &Interrupt,
    ) -> Result<()> {
        frame.write(self.memory.data_mut(&mut self.store), input, first)?;
        self.store.set_fuel(budget.fuel)?;
        let state = self.store.data_mut();
        let result = frame.columns.last().unwrap();
        state.bytes = result
            .kind
            .variable()
            .then(|| output.begin_bytes())
            .transpose()?;
        state.emit = result.kind.variable().then(|| result.values.clone());
        state.interrupt = Some(interrupt.clone());
        state.limit = budget.output;
        state.emitted = 0;
        stats.entries = stats.entries.saturating_add(1);
        stats.rows = stats.rows.saturating_add(frame.rows as u64);
        if first != 0 {
            stats.splits = stats.splits.saturating_add(1);
        }
        let status = self
            .call
            .call(&mut self.store, (frame.rows as u32, frame.start as u32));
        let state = self.store.data_mut();
        state.emit = None;
        state.interrupt = None;
        let bytes = state.bytes.take();
        let emitted = state.emitted;
        let failure = state.failure.take();
        input.check()?;
        if let Some(error) = failure {
            return Err(error);
        }
        budget.fuel = self.store.get_fuel()?;
        budget.output -= emitted;
        let status = status? as usize;
        if status > 0 && status <= frame.rows {
            let ordinal = first + status;
            bail!(
                "guest reported failure at input row {ordinal} (physical index {})",
                input.position(ordinal - 1)
            );
        }
        ensure!(status == 0, "guest reported failure ({status})");
        let written = if result.kind.variable() {
            emitted
        } else {
            result.values.len()
        };
        frame.recover(self.memory.data(&self.store), emitted, bytes, output)?;
        stats.output_bytes = stats.output_bytes.saturating_add(written as u64);
        Ok(())
    }
}

struct CallBudget {
    fuel: u64,
    output: usize,
}

impl CallBudget {
    fn new(rows: usize, widths: &[usize], output: usize) -> Self {
        let bytes = widths.iter().fold(output as u64, |total, &width| {
            total.saturating_add(width as u64)
        });
        let fuel = (FUEL * rows as u64)
            .saturating_add(bytes.saturating_mul(32))
            .min(MAX_FUEL);
        Self { fuel, output }
    }
}

/// Counts belong to a single binding and survive suspension. A segment
/// is counted at the actual guest entry, including one that traps. Output
/// counts only validated value bytes, excluding descriptors and validity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BatchStats {
    pub batches: u64,
    pub rows: u64,
    pub entries: u64,
    pub splits: u64,
    pub instances: u64,
    pub reused: u64,
    pub peak_pages: usize,
    pub output_bytes: u64,
}

pub struct BatchExecution<B: OutputBuffer> {
    stats: BatchStats,
    compiled: Compiled,
    export: String,
    signature: Signature,
    guest: Option<Guest<B>>,
    may_split: bool,
    failure: bool,
}

fn add_row(
    input: &impl BatchInput,
    row: usize,
    kinds: &[ColumnType],
    widths: &mut [usize],
) -> Result<()> {
    for (argument, (kind, width)) in kinds.iter().zip(widths).enumerate() {
        match input.value(row, argument, *kind)? {
            InputValue::Float8(_) if *kind == ColumnType::Float8 => {}
            InputValue::Bytes(bytes) if kind.variable() => {
                *width = width
                    .checked_add(bytes.len())
                    .context("input byte size overflow")?;
            }
            _ => bail!("argument mismatch"),
        }
    }
    Ok(())
}

impl<B: OutputBuffer> BatchExecution<B> {
    pub fn stats(&self) -> BatchStats {
        self.stats
    }

    pub fn independent(&self) -> bool {
        self.signature.independent
    }

    pub fn invoke(
        &mut self,
        input: &impl BatchInput,
        output: &mut impl BatchOutput<B>,
        interrupt: Interrupt,
    ) -> Result<()> {
        ensure!(!self.failure, "WASM instance failed");
        if input.rows() == 0 {
            return Ok(());
        }
        let result = self.execute(input, output, &interrupt);
        if result.is_err() {
            self.guest = None;
            self.failure = true;
        }
        result
    }

    fn execute(
        &mut self,
        input: &impl BatchInput,
        output: &mut impl BatchOutput<B>,
        interrupt: &Interrupt,
    ) -> Result<()> {
        let count = input.rows();
        ensure!(count <= MAX_ROWS, "batch exceeds maximum rows");
        let args = &self.signature.arguments;
        ensure!(args.len() == input.arity(), "argument mismatch");
        input.check()?;
        let base = self.compiled.metadata.base_bytes;
        let allowed = self.compiled.pages.end - 1;
        let min_pages = self.compiled.pages.start;
        let independent = self.signature.independent && self.may_split;
        ensure!(
            independent || count == 1,
            "ordered guest requires one row per invocation"
        );
        let mut widths = vec![0usize; args.len()];
        let required = |rows, widths: &[usize]| -> Result<usize> {
            let layout = Layout::visit(rows, widths, &self.signature, base, |_| {})?;
            Ok(layout.end.div_ceil(PAGE).max(min_pages))
        };
        let fixed = args.iter().all(|kind| !kind.variable());
        let mut largest = min_pages;
        let limit = if independent { self.signature.max_rows } else { 1 };
        let mut prefix_pages = min_pages;
        let mut single = vec![0; args.len()];
        for row in 0..count {
            if row.is_multiple_of(64) {
                input.check()?;
            }
            single.fill(0);
            add_row(input, row, args, &mut single)?;
            if !fixed {
                let need = required(1, &single)?;
                largest = largest.max(need);
                for (width, &additional) in widths.iter_mut().zip(&single) {
                    *width = width
                        .checked_add(additional)
                        .context("input byte size overflow")?;
                }
                // The budget covers all segments. Only the first legal prefix
                // and the largest single row need to fit in a fresh instance.
                if row + 1 == count.min(limit) {
                    prefix_pages = required(row + 1, &widths)?;
                }
            }
        }
        let mut budget = CallBudget::new(count, &widths, self.signature.output_limit);
        let mut pages = if let Some(guest) = &self.guest {
            guest.pages
        } else if fixed {
            required(self.signature.max_rows, &widths)?.min(allowed)
        } else {
            prefix_pages.min(allowed)
        };
        if independent {
            pages = pages.max(largest);
        }
        ensure!(pages <= allowed, "input exceeds WASM memory limit");
        ensure!(largest <= pages, "batch cannot be split");
        let mut segments = Vec::new();
        segments.try_reserve_exact(count)?;
        let mut start = 0;
        while start < count {
            widths.fill(0);
            let mut end = start;
            while end < count && end - start < limit {
                add_row(input, end, args, &mut widths)?;
                if required(end - start + 1, &widths)? > pages {
                    break;
                }
                end += 1;
            }
            ensure!(end > start, "row does not fit in WASM memory");
            segments.push(start..end);
            start = end;
        }
        input.check()?;
        if self.guest.as_ref().is_none_or(|guest| guest.pages < pages) {
            self.guest.take();
            self.guest = Some(Guest::new(&self.compiled, &self.export, pages)?);
            self.stats.instances = self.stats.instances.saturating_add(1);
            self.stats.peak_pages = self.stats.peak_pages.max(pages);
        } else {
            self.stats.reused = self.stats.reused.saturating_add(1);
        }
        self.stats.batches = self.stats.batches.saturating_add(1);
        let guest = self.guest.as_mut().unwrap();
        for range in segments {
            input.check()?;
            widths.fill(0);
            for row in range.clone() {
                add_row(input, row, args, &mut widths)?;
            }
            let frame = Frame::new(range.len(), &widths, &self.signature, base)?;
            ensure!(frame.end <= pages * PAGE, "frame exceeds instance capacity");
            guest
                .invoke(
                    input,
                    output,
                    frame,
                    range.start,
                    &mut budget,
                    &mut self.stats,
                    interrupt,
                )
                .with_context(|| {
                    format!("{} segment {}..{}", self.export, range.start, range.end)
                })?;
        }
        Ok(())
    }
}
