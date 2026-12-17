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
use ::sql_types::postgres::routines::{aggregate_support, AggregateDefinition, AggregateSupport};

impl Resolver<'_, '_> {
    /// The stored query identifies the aggregate by pg_proc OID. Rebuild the
    /// transition and final calls when constructing an executable plan.
    pub fn aggregate(self, oid: Oid) -> Result<AggregateDefinition> {
        self.aggregate_definition(self.procedure_by_oid(oid)?)
    }

    pub(super) fn aggregate_definition(self, function: Routine) -> Result<AggregateDefinition> {
        let row = self.reader.require::<Aggregate>(function.oid)?;
        if function.kind != ProcedureKind::Aggregate
            || row.aggkind != AggregateKind::Normal
            || row.aggnumdirectargs != 0
            || row.aggfinalextra != 0
            || row.aggfinalmodify != AggregateFinalModify::ReadOnly
        {
            return Err(Error::InvalidCatalog);
        }

        let state = row.aggtranstype;
        let (arguments, result) = self.aggregate_support_signature(row.aggtransfn)?;
        if arguments.split_first() != Some((&state, function.args)) || result != state {
            return Err(Error::InvalidCatalog);
        }
        if row.aggfinalfn == Oid::INVALID {
            if state != function.result {
                return Err(Error::InvalidCatalog);
            }
        } else {
            let (arguments, result) = self.aggregate_support_signature(row.aggfinalfn)?;
            if arguments != [state] || result != function.result {
                return Err(Error::InvalidCatalog);
            }
        }
        // A strict count transition cannot derive its first state from
        // its input. Validate the seed here so stored views fail on reload too.
        let transition = aggregate_support(row.aggtransfn);
        let initial_value = match (&row.agginitval, state) {
            (Some(text), Oid::INT8) => Some(text.parse().map_err(|_| Error::InvalidCatalog)?),
            (None, _) if !transition.is_some_and(AggregateSupport::requires_initial_value) => None,
            _ => return Err(Error::InvalidCatalog),
        };
        Ok(AggregateDefinition {
            implementation: transition
                .and_then(|support| support.resolve(state, row.aggfinalfn, function.result)),
            result_type: function.result,
            initial_value,
        })
    }
}

#[test]
fn aggregate_support_must_be_visible_and_match_the_state() -> error::Result<()> {
    use ::sql_types::postgres::{builtins::procedure::*, routines::AggregateImplementation};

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
    let sum = writer.read.require::<Aggregate>(SUM_INT8)?;
    assert_eq!(
        original.aggregate(sum.aggfnoid)?.implementation,
        Some(AggregateImplementation::BigintSum)
    );
    // numeric_sum and numeric_poly_sum have the same SQL signature. Only
    // numeric_poly_sum can consume the internal state of int8_avg_accum.
    let incompatible = Aggregate {
        aggfinalfn: NUMERIC_SUM,
        ..sum.clone()
    };
    writer.change(Some(&sum), Some(&incompatible))?;
    let intermediate = engine.catalog_snapshot(&transaction)?;
    assert!(db
        .resolver(&intermediate)
        .aggregate(SUM_INT8)?
        .implementation
        .is_none());
    for oid in [SUM_FLOAT4, SUM_FLOAT8, SUM_NUMERIC] {
        assert!(original.aggregate(oid)?.implementation.is_none());
    }
    let missing_final = Aggregate {
        aggfinalfn: Oid::INVALID,
        ..sum.clone()
    };
    writer.change(Some(&incompatible), Some(&missing_final))?;
    writer.remove(&writer.read.require::<Aggregate>(COUNT_ANY)?)?;
    writer.remove(&writer.read.require::<Proc>(INT4_SUM)?)?;
    let changed = engine.catalog_snapshot(&transaction)?;
    let local = db.resolver(&changed);
    for oid in [SUM_INT8, COUNT_ANY, SUM_INT4] {
        assert!(matches!(local.aggregate(oid), Err(Error::InvalidCatalog)));
        original.aggregate(oid)?;
    }
    engine.abort(&transaction)?;
    Ok(())
}
