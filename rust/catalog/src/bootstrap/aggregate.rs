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

//! PostgreSQL 19 pg_aggregate declarations for the registered COUNT and SUM overloads.

use super::*;
use ::sql_types::postgres::builtins::procedure::*;

fn ordinary(function: Oid, transition: Oid, combine: Oid, state: Oid) -> Aggregate {
    Aggregate {
        aggfnoid: function,
        aggkind: AggregateKind::Normal,
        aggnumdirectargs: 0,
        aggtransfn: transition,
        aggfinalfn: Oid::INVALID,
        aggcombinefn: combine,
        aggserialfn: Oid::INVALID,
        aggdeserialfn: Oid::INVALID,
        aggmtransfn: Oid::INVALID,
        aggminvtransfn: Oid::INVALID,
        aggmfinalfn: Oid::INVALID,
        aggfinalextra: 0,
        aggmfinalextra: 0,
        aggfinalmodify: AggregateFinalModify::ReadOnly,
        aggmfinalmodify: AggregateFinalModify::ReadOnly,
        aggsortop: Oid::INVALID,
        aggtranstype: state,
        aggtransspace: 0,
        aggmtranstype: Oid::INVALID,
        aggmtransspace: 0,
        agginitval: None,
        aggminitval: None,
    }
}

fn count(function: Oid, transition: Oid, inverse: Oid) -> Aggregate {
    Aggregate {
        aggmtransfn: transition,
        aggminvtransfn: inverse,
        aggmtranstype: Oid::INT8,
        agginitval: Some("0".into()),
        aggminitval: Some("0".into()),
        ..ordinary(function, transition, INT8PL, Oid::INT8)
    }
}

fn integer_sum(function: Oid, transition: Oid, moving: Oid, inverse: Oid) -> Aggregate {
    Aggregate {
        aggmtransfn: moving,
        aggminvtransfn: inverse,
        aggmfinalfn: INT2INT4_SUM,
        aggmtranstype: Oid::INT8_ARRAY,
        aggminitval: Some("{0,0}".into()),
        ..ordinary(function, transition, INT8PL, Oid::INT8)
    }
}

pub(super) fn entries() -> [Aggregate; 8] {
    [
        count(COUNT_STAR, INT8INC, INT8DEC),
        count(COUNT_ANY, INT8INC_ANY, INT8DEC_ANY),
        integer_sum(SUM_INT2, INT2_SUM, INT2_AVG_ACCUM, INT2_AVG_ACCUM_INV),
        integer_sum(SUM_INT4, INT4_SUM, INT4_AVG_ACCUM, INT4_AVG_ACCUM_INV),
        ordinary(SUM_FLOAT4, FLOAT4PL, FLOAT4PL, Oid::FLOAT4),
        ordinary(SUM_FLOAT8, FLOAT8PL, FLOAT8PL, Oid::FLOAT8),
        Aggregate {
            aggfinalfn: NUMERIC_POLY_SUM,
            aggserialfn: INT8_AVG_SERIALIZE,
            aggdeserialfn: INT8_AVG_DESERIALIZE,
            aggmtransfn: INT8_AVG_ACCUM,
            aggminvtransfn: INT8_AVG_ACCUM_INV,
            aggmfinalfn: NUMERIC_POLY_SUM,
            aggtransspace: 48,
            aggmtranstype: Oid::INTERNAL,
            aggmtransspace: 48,
            ..ordinary(SUM_INT8, INT8_AVG_ACCUM, INT8_AVG_COMBINE, Oid::INTERNAL)
        },
        Aggregate {
            aggfinalfn: NUMERIC_SUM,
            aggserialfn: NUMERIC_AVG_SERIALIZE,
            aggdeserialfn: NUMERIC_AVG_DESERIALIZE,
            aggmtransfn: NUMERIC_AVG_ACCUM,
            aggminvtransfn: NUMERIC_ACCUM_INV,
            aggmfinalfn: NUMERIC_SUM,
            aggtransspace: 128,
            aggmtranstype: Oid::INTERNAL,
            aggmtransspace: 128,
            ..ordinary(SUM_NUMERIC, NUMERIC_AVG_ACCUM, NUMERIC_AVG_COMBINE, Oid::INTERNAL)
        },
    ]
}

#[test]
fn aggregate_rows_reference_installed_functions_and_nullable_initial_values() -> error::Result<()> {
    use ::sql_types::postgres::routines::ProcedureKind;

    let directory = tempfile::tempdir()?;
    let engine = races::store(directory.path());
    let snapshot = engine.snapshot(None)?;
    let reader = ClusterCatalog
        .shared(&snapshot)
        .database(DEFAULT_DATABASE)?;
    let aggregates = reader.all::<Aggregate>()?;
    assert_eq!(aggregates.len(), 8);
    for aggregate in aggregates {
        assert_eq!(reader.require::<Proc>(aggregate.aggfnoid)?.prokind, ProcedureKind::Aggregate);
        for function in [
            aggregate.aggtransfn,
            aggregate.aggfinalfn,
            aggregate.aggcombinefn,
            aggregate.aggserialfn,
            aggregate.aggdeserialfn,
            aggregate.aggmtransfn,
            aggregate.aggminvtransfn,
            aggregate.aggmfinalfn,
        ] {
            if function != Oid::INVALID {
                assert_eq!(reader.require::<Proc>(function)?.prokind, ProcedureKind::Function);
            }
        }
        reader.require::<TypeDefinition>(aggregate.aggtranstype)?;
        if aggregate.aggmtranstype != Oid::INVALID {
            reader.require::<TypeDefinition>(aggregate.aggmtranstype)?;
        }
    }
    let attributes = reader.attributes(Aggregate::DEF.oid)?;
    assert_eq!(attributes.len(), 22);
    assert_eq!(attributes[0].atttypid, Oid::REGPROC);
    for initial in &attributes[20..] {
        assert_eq!((initial.atttypid, initial.attnotnull), (Oid::TEXT, 0));
    }
    let mut sum = reader.require::<Aggregate>(SUM_INT4)?;
    assert_eq!(sum.agginitval, None);
    assert_eq!(sum.aggminitval.as_deref(), Some("{0,0}"));
    sum.aggminitval = Some(String::new());
    assert_eq!(Aggregate::decode(sum.aggfnoid.into(), &sum.encode()?)?, sum);
    Ok(())
}
