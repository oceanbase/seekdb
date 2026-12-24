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
    pub fn aggregate_type(self, oid: Oid) -> Result<sql_types::SqlType> {
        if let Some(ty) = oid.as_builtin() { return Ok(ty.sql_type()); }
        let ty = self.reader.require::<TypeDefinition>(oid)?;
        self.resolve_type(oid, -1, ty.typcollation)
    }

    /// Bind an ordered-set implementation only after checking the aggregate's
    /// own input signature, transition state and final routine in this snapshot.
    pub fn ordered_aggregate_kernel(self, oid: Oid) -> Result<Option<Oid>> {
        use ::sql_types::postgres::builtins::procedure;
        if oid < Oid::FIRST_USER {
            return Ok(procedure::ordered_set(oid).map(|_| oid));
        }
        let p = self.reader.require::<Proc>(oid)?;
        if p.prokind != ProcedureKind::Aggregate { return Ok(None); }
        let row = self.reader.require::<Aggregate>(oid)?;
        if row.aggkind == AggregateKind::Normal { return Ok(None); }
        let kernel = procedure::ordered_kernel(row.aggfinalfn).ok_or(Error::InvalidCatalog)?;
        let signature = procedure::signature(kernel).ok_or(Error::InvalidCatalog)?;
        let base = self.reader.require::<Aggregate>(kernel)?;
        if row.aggkind != base.aggkind || row.aggnumdirectargs != base.aggnumdirectargs
            || row.aggtransfn != base.aggtransfn || row.aggtranstype != base.aggtranstype
            || row.aggfinalextra != base.aggfinalextra || row.agginitval.is_some()
            || p.proargtypes != crate::records::argument_vector(signature.args())
            || p.prorettype != signature.result || p.provariadic != signature.variadic
        {
            return Err(Error::InvalidCatalog);
        }
        self.aggregate(kernel)?;
        Ok(Some(kernel))
    }

    /// Resolve all support entries in the same snapshot as the call.
    pub fn user_aggregate(self, oid: Oid, moving: bool, actual: &[sql_types::SqlType]) -> Result<crate::TransitionSpec> {
        let p = self.reader.require::<Proc>(oid)?;
        if p.prokind != ProcedureKind::Aggregate || !p.user_defined() {
            return Err(Error::WrongObjectType);
        }
        let row = self.reader.require::<Aggregate>(oid)?;
        let state_type = |state: Oid| {
            if matches!(state,Oid::ANYELEMENT | Oid::ANYCOMPATIBLE) && state == p.provariadic {
                actual.last().and_then(|ty| ty.oid().array_element()).unwrap_or(state)
            } else {state}
        };
        Ok(if moving && row.aggmtransfn != Oid::INVALID {
            crate::TransitionSpec {
                combine: Oid::INVALID,
                state: state_type(row.aggmtranstype), step: row.aggmtransfn, inverse: row.aggminvtransfn,
                finish: row.aggmfinalfn, initial: row.aggminitval,
            }
        } else {
            crate::TransitionSpec {
                combine: row.aggcombinefn,
                state: state_type(row.aggtranstype), step: row.aggtransfn, inverse: Oid::INVALID,
                finish: row.aggfinalfn, initial: row.agginitval,
            }
        })
    }

    pub fn aggregate_callback(self, oid: Oid) -> Result<query::Candidate> {
        let p = self.reader.require::<Proc>(oid)?;
        if p.prokind != ProcedureKind::Function || p.proretset != 0 { return Err(Error::WrongObjectType); }
        self.candidate(p)
    }

    /// The stored query identifies the aggregate by pg_proc OID. Rebuild the
    /// transition and final calls when constructing an executable plan.
    pub fn aggregate(self, oid: Oid) -> Result<AggregateDefinition> {
        self.aggregate_definition(self.procedure_by_oid(oid)?)
    }

    pub(super) fn aggregate_definition(self, function: Routine) -> Result<AggregateDefinition> {
        let row = self.reader.require::<Aggregate>(function.oid)?;
        use ::sql_types::postgres::builtins::procedure;
        if let Some(kind) = procedure::ordered_set(function.oid) {
            let (category, transition, modify) = if kind.hypothetical() {
                (AggregateKind::Hypothetical, procedure::ORDERED_SET_TRANSITION_MULTI, AggregateFinalModify::ReadWrite)
            } else {
                (AggregateKind::OrderedSet, procedure::ORDERED_SET_TRANSITION, AggregateFinalModify::Shareable)
            };
            let direct = usize::from(kind != procedure::OrderedSet::Mode);
            let extra = kind != procedure::OrderedSet::PercentileCont;
            let final_fn = self.aggregate_support_signature(row.aggfinalfn)?;
            let args = if extra { function.args } else { function.args.get(..direct).ok_or(Error::InvalidCatalog)? };
            if function.kind != ProcedureKind::Aggregate || row.aggkind != category
                || Some(row.aggfinalfn) != procedure::ordered_final(function.oid)
                || row.aggnumdirectargs as usize != direct || row.aggtransfn != transition
                || row.aggfinalmodify != modify || row.aggfinalextra != i64::from(extra)
                || row.aggtranstype != Oid::INTERNAL || row.agginitval.is_some()
                || final_fn.args().split_first() != Some((&Oid::INTERNAL, args)) || final_fn.result != function.result
                || final_fn.variadic != function.variadic
            {
                return Err(Error::InvalidCatalog);
            }
            let support = self.aggregate_support_signature(transition)?;
            return Ok(AggregateDefinition {
                transition, transition_strict: support.null_behavior.is_strict(), final_function: row.aggfinalfn,
                state_type: row.aggtranstype, result_type: function.result, initial_value: None,
            });
        }
        if function.kind != ProcedureKind::Aggregate
            || row.aggkind != AggregateKind::Normal
            || row.aggnumdirectargs != 0
            || !matches!(row.aggfinalextra, 0 | 1)
            || row.aggfinalmodify != AggregateFinalModify::ReadOnly
        {
            return Err(Error::InvalidCatalog);
        }

        let state = row.aggtranstype;
        let transition = self.aggregate_support_signature(row.aggtransfn)?;
        if transition.args().split_first() != Some((&state, function.args)) || transition.result != state {
            return Err(Error::InvalidCatalog);
        }
        if row.aggfinalfn == Oid::INVALID {
            if row.aggfinalextra != 0 || state != function.result {
                return Err(Error::InvalidCatalog);
            }
        } else {
            let final_function = self.aggregate_support_signature(row.aggfinalfn)?;
            let extra = if row.aggfinalextra == 1 { function.args } else { &[] };
            if final_function.args().split_first() != Some((&state, extra))
                || final_function.result != function.result
            {
                return Err(Error::InvalidCatalog);
            }
        }
        // Without a seed a strict transition initializes the state from its
        // first non-null argument. This requires a compatible input type.
        let transition_strict = transition.null_behavior.is_strict();
        match (row.agginitval.as_deref(), state) {
            (Some(text), Oid::INT8) if text.parse::<i64>().is_ok() => {}
            (Some(text), Oid::INT8_ARRAY | Oid::FLOAT8_ARRAY) => {
                let seed = ::sql_types::postgres::Array::parse(text, state)
                    .ok_or(Error::InvalidCatalog)?;
                let width = if state == Oid::INT8_ARRAY { 2 }
                    else if row.aggtransfn == ::sql_types::postgres::builtins::procedure::FLOAT8_REGR_ACCUM { 8 }
                    else { 3 };
                if seed.elements.len() != width || seed.elements.iter().any(Option::is_none) {
                    return Err(Error::InvalidCatalog);
                }
            }
            (None, _) if !transition_strict || function.args.first() == Some(&state) => {}
            _ => return Err(Error::InvalidCatalog),
        }
        Ok(AggregateDefinition {
            transition: row.aggtransfn,
            transition_strict,
            final_function: row.aggfinalfn,
            state_type: state,
            result_type: function.result,
            initial_value: row.agginitval,
        })
    }
}

#[test]
fn aggregate_support_must_be_visible_and_match_the_state() -> error::Result<()> {
    use ::sql_types::postgres::builtins::procedure::*;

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
    let definition = original.aggregate(sum.aggfnoid)?;
    assert_eq!(definition.transition, INT8_AVG_ACCUM);
    assert!(!definition.transition_strict);
    assert_eq!(definition.state_type, Oid::INTERNAL);
    assert_eq!(definition.final_function, NUMERIC_POLY_SUM);
    assert!(original.aggregate(COUNT_ANY)?.transition_strict);
    // numeric_sum and numeric_poly_sum have the same SQL signature. Only
    // numeric_poly_sum can consume the internal state of int8_avg_accum.
    let incompatible = Aggregate {
        aggfinalfn: NUMERIC_SUM,
        ..sum.clone()
    };
    writer.change(Some(&sum), Some(&incompatible))?;
    let intermediate = engine.catalog_snapshot(&transaction)?;
    // The plan builder checks the process-specific INTERNAL layout. The
    // catalog must expose the selected OID, even if there is no local kernel.
    assert_eq!(db.resolver(&intermediate).aggregate(SUM_INT8)?.final_function, NUMERIC_SUM);
    for (oid, transition) in [
        (SUM_FLOAT4, FLOAT4PL),
        (SUM_FLOAT8, FLOAT8PL),
        (SUM_NUMERIC, NUMERIC_AVG_ACCUM),
    ] {
        assert_eq!(original.aggregate(oid)?.transition, transition);
    }
    // Both hypothetical rank functions return int8 with identical arguments.
    // Accepting a swapped final would change the result for repeated keys.
    let rank = writer.read.require::<Aggregate>(HYPOTHETICAL_RANK)?;
    let swapped = Aggregate { aggfinalfn: DENSE_RANK_FINAL, ..rank.clone() };
    writer.change(Some(&rank), Some(&swapped))?;
    let missing_final = Aggregate {
        aggfinalfn: Oid::INVALID,
        ..sum.clone()
    };
    writer.change(Some(&incompatible), Some(&missing_final))?;
    writer.remove(&writer.read.require::<Aggregate>(COUNT_ANY)?)?;
    writer.remove(&writer.read.require::<Proc>(INT4_SUM)?)?;
    let changed = engine.catalog_snapshot(&transaction)?;
    let local = db.resolver(&changed);
    for oid in [SUM_INT8, COUNT_ANY, SUM_INT4, HYPOTHETICAL_RANK] {
        assert!(matches!(local.aggregate(oid), Err(Error::InvalidCatalog)));
        original.aggregate(oid)?;
    }
    engine.abort(&transaction)?;
    Ok(())
}
