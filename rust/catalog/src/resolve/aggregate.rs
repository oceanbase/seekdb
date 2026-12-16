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

//! Resolve the ordinary aggregation path in the same snapshot as the query.
use super::*;
use ::sql_types::postgres::routines::AggregateDefinition;

impl Resolver<'_, '_> {
    /// The stored query identifies the aggregate by pg_proc OID. Rebuild the
    /// transition and final calls when constructing an executable plan.
    pub fn aggregate(self, oid: Oid) -> Result<AggregateDefinition> {
        self.aggregate_row(self.reader.require::<Proc>(oid)?)
    }

    pub(super) fn aggregate_row(self, procedure: Proc) -> Result<AggregateDefinition> {
        let function = self.function_row(procedure)?;
        let oid = function.oid;
        let row = self.reader.require::<Aggregate>(oid)?;
        if function.kind != ProcedureKind::Aggregate
            || row.aggkind != AggregateKind::Normal
            || row.aggnumdirectargs != 0
            || row.aggfinalextra != 0
            || row.aggfinalmodify != AggregateFinalModify::ReadOnly
        {
            return Err(Error::InvalidCatalog);
        }

        let state = row.aggtranstype;
        let (arguments, result) = self.support_signature(row.aggtransfn)?;
        if arguments.split_first() != Some((&state, function.args)) || result != state {
            return Err(Error::InvalidCatalog);
        }
        if row.aggfinalfn == Oid::INVALID {
            if state != function.result {
                return Err(Error::InvalidCatalog);
            }
        } else {
            let (arguments, result) = self.support_signature(row.aggfinalfn)?;
            if arguments != [state] || result != function.result {
                return Err(Error::InvalidCatalog);
            }
        }
        // A strict count transition cannot derive its first state from
        // its input. Validate the seed here so stored views fail on reload too.
        let initial_value = match (&row.agginitval, state) {
            (Some(text), Oid::INT8) => Some(text.parse().map_err(|_| Error::InvalidCatalog)?),
            (None, _) if !matches!(row.aggtransfn, Oid(1219 | 2804 | 3546 | 3547)) => None,
            _ => return Err(Error::InvalidCatalog),
        };
        Ok(AggregateDefinition {
            transition_function: row.aggtransfn,
            final_function: row.aggfinalfn,
            state_type: state,
            initial_value,
        })
    }

    fn support_signature(self, oid: Oid) -> Result<(&'static [Oid], Oid)> {
        let row = self.reader.require::<Proc>(oid)?;
        let (arguments, result) = if let Some(procedure) = aggregate_support(oid) {
            (procedure.args, procedure.result)
        } else {
            let function = routine(oid).ok_or(Error::InvalidCatalog)?;
            if function.kind != ProcedureKind::Function {
                return Err(Error::InvalidCatalog);
            }
            (function.args, function.result)
        };
        self.check_signature(&row, arguments, result, ProcedureKind::Function, Oid::INVALID)?;
        Ok((arguments, result))
    }
}

#[test]
fn aggregate_support_must_be_visible_and_match_the_state() -> error::Result<()> {
    let directory = tempfile::tempdir()?;
    let engine = races::store(directory.path());
    let cache = Cache::default();
    let view = engine.snapshot(None)?;
    let db = ClusterCatalog
        .database(&view, DEFAULT_DATABASE)?
        .with_cache(&cache);
    let original = db.resolver(&view);
    let transaction = engine.begin(engine::Isolation::ReadCommitted, false)?;
    let writer = Writer {
        read: db.local(&view),
        tx: &engine.catalog_transaction(&transaction),
    };
    let sum = writer.read.require::<Aggregate>(Oid(2107))?;
    assert_eq!(original.aggregate(sum.aggfnoid)?.final_function, Oid(3388));
    let missing_final = Aggregate {
        aggfinalfn: Oid::INVALID,
        ..sum.clone()
    };
    writer.change(Some(&sum), Some(&missing_final))?;
    writer.remove(&writer.read.require::<Aggregate>(Oid(2147))?)?;
    writer.remove(&writer.read.require::<Proc>(Oid(1841))?)?;
    let changed = engine.catalog_snapshot(&transaction)?;
    let local = db.resolver(&changed);
    for oid in [Oid(2107), Oid(2147), Oid(2108)] {
        assert!(matches!(local.aggregate(oid), Err(Error::InvalidCatalog)));
        original.aggregate(oid)?;
    }
    engine.abort(&transaction)?;
    Ok(())
}
