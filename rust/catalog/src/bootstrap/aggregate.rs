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
        ..ordinary(function, transition, Oid(463), Oid::INT8)
    }
}

fn integer_sum(function: Oid, transition: Oid, moving: Oid, inverse: Oid) -> Aggregate {
    Aggregate {
        aggmtransfn: moving,
        aggminvtransfn: inverse,
        aggmfinalfn: Oid(3572),
        aggmtranstype: Oid::INT8_ARRAY,
        aggminitval: Some("{0,0}".into()),
        ..ordinary(function, transition, Oid(463), Oid::INT8)
    }
}

pub(super) fn entries() -> [Aggregate; 8] {
    [
        count(Oid(2803), Oid(1219), Oid(3546)),
        count(Oid(2147), Oid(2804), Oid(3547)),
        integer_sum(Oid(2109), Oid(1840), Oid(1962), Oid(3570)),
        integer_sum(Oid(2108), Oid(1841), Oid(1963), Oid(3571)),
        ordinary(Oid(2110), Oid(204), Oid(204), Oid::FLOAT4),
        ordinary(Oid(2111), Oid(218), Oid(218), Oid::FLOAT8),
        Aggregate {
            aggfinalfn: Oid(3388),
            aggserialfn: Oid(2786),
            aggdeserialfn: Oid(2787),
            aggmtransfn: Oid(2746),
            aggminvtransfn: Oid(3387),
            aggmfinalfn: Oid(3388),
            aggtransspace: 48,
            aggmtranstype: Oid::INTERNAL,
            aggmtransspace: 48,
            ..ordinary(Oid(2107), Oid(2746), Oid(2785), Oid::INTERNAL)
        },
        Aggregate {
            aggfinalfn: Oid(3178),
            aggserialfn: Oid(2740),
            aggdeserialfn: Oid(2741),
            aggmtransfn: Oid(2858),
            aggminvtransfn: Oid(3548),
            aggmfinalfn: Oid(3178),
            aggtransspace: 128,
            aggmtranstype: Oid::INTERNAL,
            aggmtransspace: 128,
            ..ordinary(Oid(2114), Oid(2858), Oid(3337), Oid::INTERNAL)
        },
    ]
}

#[test]
fn aggregate_rows_reference_installed_functions_and_nullable_initial_values() -> error::Result<()> {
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
    let mut sum = reader.require::<Aggregate>(Oid(2108))?;
    assert_eq!(sum.agginitval, None);
    assert_eq!(sum.aggminitval.as_deref(), Some("{0,0}"));
    sum.aggminitval = Some(String::new());
    assert_eq!(Aggregate::decode(sum.aggfnoid.into(), &sum.encode()?)?, sum);
    Ok(())
}
