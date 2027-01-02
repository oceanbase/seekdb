// Copyright (c) 2025 OceanBase.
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

//! Read-only plans for repeated text queries. Keep the parse and statement
//! checks on every call. Only direct integer comparisons can supply inputs,
//! so column labels, ordering positions and other constants stay in the key.

use super::{parse, prepared::ReadScope, ReadExecution, ReadPlan};
use crate::{rows::Access, CompileSettings, QuerySource, Statement};
use binding::state::Parameters;
use parser::{BinaryOperator, Node, NodeKind};
use physical_plan::{PrimaryKeySelection, PrimaryScan, ScanAccess};
use query::Expr;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock};
use values::ScalarValueView;

// One shared allowance regardless of connection count. A collision may
// displace a plan but can never substitute for checking its full identity.
const SLOT_BYTES: usize = 8 * 1024;
const SLOTS: usize = 512;

#[derive(Default)]
pub(crate) struct Templates(OnceLock<Box<[Mutex<Slot>]>>);

#[derive(Default)]
struct Slot {
    recent: Option<u64>,
    declined: Option<u64>,
    entry: Option<Arc<Entry>>,
}

struct Entry {
    database: catalog::Oid,
    source: Box<[u8]>,
    settings: CompileSettings,
    scope: ReadScope,
    plan: Arc<ReadPlan>,
}

struct Inputs<'a> {
    sql: &'a [u8],
    source: Vec<u8>,
    offset: usize,
    values: Vec<i64>,
}

impl<'a> Inputs<'a> {
    fn extract(query: QuerySource<'a>) -> Option<Self> {
        let select = query.node.as_query()?;
        let filter = select.filter()?.as_node();
        let [table] = select.sources() else {
            return None;
        };
        table.table_relation()?;
        if query.source.len() > 4096
            || query.source.contains(&b'$')
            || select.set_query().is_some()
            || select.contains_with_clause()
        {
            return None;
        }
        let mut inputs = Self {
            sql: query.source,
            source: Vec::new(),
            offset: 0,
            values: Vec::new(),
        };
        inputs.predicate(filter)?;
        inputs
            .source
            .extend_from_slice(&inputs.sql[inputs.offset..]);
        Some(inputs)
    }

    fn predicate(&mut self, node: &Node) -> Option<()> {
        use BinaryOperator::*;
        if let Some((subject, low, high, _)) = node.between_expression() {
            subject.column_path()?;
            self.integer(low)?;
            return self.integer(high);
        }
        let (op, left, right) = node.binary_expression()?;
        match op {
            LogicalAnd | LogicalOr => {
                self.predicate(left)?;
                self.predicate(right)
            }
            Equal | NotEqual | Less | LessEqual | Greater | GreaterEqual => {
                if left.column_path().is_some() {
                    self.integer(right)
                } else {
                    right.column_path()?;
                    self.integer(left)
                }
            }
            _ => None,
        }
    }

    fn integer(&mut self, node: &Node) -> Option<()> {
        if node.kind() != NodeKind::Int {
            return None;
        }
        let span = node.span();
        let digits = self.sql.get(span.start..span.end)?;
        if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
            return None;
        }
        let value = i64::try_from(node.literal()?.integer).ok()?;
        self.source
            .extend_from_slice(self.sql.get(self.offset..span.start)?);
        self.values.push(value);
        use std::io::Write;
        write!(&mut self.source, "${}", self.values.len()).ok()?;
        self.offset = span.end;
        Some(())
    }

    fn accepts(&self, plan: &ReadPlan) -> bool {
        self.values
            .iter()
            .enumerate()
            .all(|(i, &v)| plan.parameter_type(i) == Some(Expr::signed_integer_type(v)))
    }

    fn bind(&self, plan: Arc<ReadPlan>) -> ReadExecution {
        let parameters = self
            .values
            .iter()
            .map(|&v| {
                ScalarValueView::signed_with_type(Expr::signed_integer_type(v), v)
                    .expect("integer fits its declared type")
                    .into_owned()
            })
            .collect();
        ReadExecution::Prepared(plan, parameters, None)
    }
}

impl Templates {
    pub(super) fn lookup(
        &self,
        access: &Access<'_>,
        query: QuerySource<'_>,
    ) -> error::Result<Option<ReadExecution>> {
        let Some(generation) = access.snapshot.catalog_generation() else {
            return Ok(None);
        };
        if !access.bindings.borrow().is_empty() {
            return Ok(None);
        }
        let Some(inputs) = Inputs::extract(query) else {
            return Ok(None);
        };
        let database = access.instance.catalog()?.database_oid();
        let slots = self
            .0
            .get_or_init(|| (0..SLOTS).map(|_| Mutex::default()).collect());
        let mut hash = DefaultHasher::new();
        database.hash(&mut hash);
        inputs.source.hash(&mut hash);
        let slot = &slots[hash.finish() as usize % SLOTS];
        generation.hash(&mut hash);
        for &value in &inputs.values {
            Expr::signed_integer_type(value).oid().hash(&mut hash);
        }
        let key = hash.finish();
        let (cached, seen) = {
            let mut slot = slot.lock().unwrap();
            (
                slot.entry.clone(),
                slot.recent.replace(key) == Some(key) && slot.declined != Some(key),
            )
        };
        if let Some(entry) = cached {
            if entry.database == database
                && entry.settings == query.settings
                && entry.source.as_ref() == inputs.source
                && inputs.accepts(&entry.plan)
                && entry.scope.reopen_shared(access)?
            {
                return Ok(Some(inputs.bind(entry.plan.clone())));
            }
        }

        // One-shot SQL must not evict a useful template. Negative hints
        // only suppress speculative compilation, never normal planning.
        if !seen {
            return Ok(None);
        }

        // Compile with no execution values or inherited bindings. Unsupported
        // shapes and speculative errors return to normal planning, which owns
        // the original source positions and diagnostics.
        let scratch = access.with_common(access.common);
        let Some(entry) = Entry::compile(&scratch, &inputs, query.settings, database) else {
            slot.lock().unwrap().declined = Some(key);
            return Ok(None);
        };
        if !entry.scope.reopen_shared(access)? {
            return Ok(None);
        }
        let execution = inputs.bind(entry.plan.clone());
        let old = slot.lock().unwrap().entry.replace(Arc::new(entry));
        drop(old);
        Ok(Some(execution))
    }
}

impl Entry {
    fn compile(
        access: &Access<'_>,
        inputs: &Inputs<'_>,
        settings: CompileSettings,
        database: catalog::Oid,
    ) -> Option<Entry> {
        let parsed = parse(&inputs.source, settings).ok()?;
        let Statement::Select {
            query,
            explain: None,
        } = parsed.classify().ok()?
        else {
            return None;
        };
        let types: Vec<_> = inputs
            .values
            .iter()
            .map(|&v| Some(Expr::signed_integer_type(v).clone()))
            .collect();
        let resolver = access.resolver().ok()?;
        let analyzed = crate::select::analyze_select(
            resolver,
            b"",
            query,
            crate::select::SelectPurpose::Execute(Parameters::Prepared(&types)),
            || Ok(access),
        )
        .ok()?;
        let base = analyzed.single_base_table()?;
        base.primary_key?;
        let crate::rows::Source::Stored(table, _, None) = &base.handle else {
            return None;
        };
        if table.is_partitioned() {
            return None;
        }
        let plan = analyzed.plan(resolver).ok()?;
        // Parameterization can lose a selective index path. Never replace
        // ordinary planning with an unbounded table scan.
        let (
            _,
            ScanAccess::Table(PrimaryScan::Serial(
                PrimaryKeySelection::Point(_) | PrimaryKeySelection::Range { .. },
            )),
        ) = plan.scan()?
        else {
            return None;
        };
        if !inputs.accepts(&plan) {
            return None;
        }
        let (binding, bytes) = plan.generic_read()?;
        let scope = ReadScope::capture(access, Some(binding?)).ok()??;
        let retained = bytes
            + inputs.source.len()
            + size_of::<Entry>()
            + scope.heap_bytes()
            + 4 * size_of::<usize>();
        if retained > SLOT_BYTES {
            return None;
        }
        Some(Entry {
            database,
            source: inputs.source.as_slice().into(),
            settings,
            scope,
            plan: Arc::new(plan),
        })
    }
}
