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

//! A user aggregate owns a pg_proc signature and one pg_aggregate row.
//! Drop dependencies belong to the routine, including moving support calls.

use super::*;
use crate::DependencyEdge;
use sql_types::postgres::routines::{ProcedureKind, Volatility};

pub struct TransitionSpec {
    pub state: Oid,
    pub step: Oid,
    pub inverse: Oid,
    pub finish: Oid,
    pub initial: Option<String>,
}

pub struct AggregateSpec {
    pub inputs: Vec<Oid>,
    pub support: Oid,
    pub space: i32,
    pub moving_space: i32,
    pub parallel: &'static str,
    pub result: Oid,
    pub normal: TransitionSpec,
    pub moving: Option<TransitionSpec>,
}

impl Aggregate {
    pub(crate) fn references(&self, proc: &Proc) -> Result<query::codec::References, Error> {
        let mut refs = query::codec::References::default();
        for arg in proc.proargtypes.split_ascii_whitespace() {
            let oid = Oid(arg.parse().map_err(|_| Error::InvalidCatalog)?);
            if oid.0 >= crate::FIRST {
                refs.row_types.insert(oid);
            }
        }
        refs.procedures.extend(
            [
                proc.prosupport,
                self.aggtransfn,
                self.aggfinalfn,
                self.aggmtransfn,
                self.aggminvtransfn,
                self.aggmfinalfn,
            ]
            .into_iter()
            .filter(|id| id.0 >= crate::FIRST),
        );
        refs.row_types.extend(
            [proc.prorettype, self.aggtranstype, self.aggmtranstype]
                .into_iter()
                .filter(|id| id.0 >= crate::FIRST),
        );
        Ok(refs)
    }
}

impl CatalogEdit<'_> {
    pub fn stage_aggregate(&self, name: TableName<'_>, spec: AggregateSpec) -> Result<(), Error> {
        check_name(name.table)?;
        if spec.support != Oid::INVALID && !self.superuser()? {
            return Err(Error::PermissionDenied("function support"));
        }
        let w = self.writer();
        let ns = self.creation_namespace(w.read, name.schema)?;
        let signature = crate::records::argument_vector(&spec.inputs);
        if w.read
            .lookup::<Proc>(Oid(2691), &procedure_key(name.table, &signature, ns.oid))?
            .is_some()
        {
            return Err(Error::FunctionExists(name.table.into()));
        }
        let oid = w.oid()?;
        let proc = Proc {
            oid,
            proname: name.table.into(),
            pronamespace: ns.oid,
            proowner: self.actor,
            proparallel: spec.parallel.into(),
            prosupport: spec.support,
            prosecdef: 0,
            proleakproof: 0,
            proacl: None,
            prolang: Oid(12),
            prorettype: spec.result,
            pronargs: spec.inputs.len().try_into()?,
            provariadic: Oid::INVALID,
            proargtypes: signature,
            proallargtypes: None,
            proargmodes: None,
            proargnames: None,
            proisstrict: 0,
            proretset: 0,
            provolatile: Volatility::Immutable,
            prokind: ProcedureKind::Aggregate,
            prosrc: "aggregate_dummy".into(),
            probin: None,
            prosqlbody: None,
            pronargdefaults: 0,
            proargdefaults: None,
            _body: Vec::new(),
        };
        let moving = spec.moving.as_ref();
        let agg = Aggregate {
            aggfnoid: oid,
            aggkind: AggregateKind::Normal,
            aggnumdirectargs: 0,
            aggtransfn: spec.normal.step,
            aggfinalfn: spec.normal.finish,
            aggcombinefn: Oid::INVALID,
            aggserialfn: Oid::INVALID,
            aggdeserialfn: Oid::INVALID,
            aggmtransfn: moving.map_or(Oid::INVALID, |m| m.step),
            aggminvtransfn: moving.map_or(Oid::INVALID, |m| m.inverse),
            aggmfinalfn: moving.map_or(Oid::INVALID, |m| m.finish),
            aggfinalextra: 0,
            aggmfinalextra: 0,
            aggfinalmodify: AggregateFinalModify::ReadOnly,
            aggmfinalmodify: AggregateFinalModify::ReadOnly,
            aggsortop: Oid::INVALID,
            aggtranstype: spec.normal.state,
            aggtransspace: spec.space.into(),
            aggmtranstype: moving.map_or(Oid::INVALID, |m| m.state),
            aggmtransspace: spec.moving_space.into(),
            agginitval: spec.normal.initial,
            aggminitval: spec.moving.and_then(|m| m.initial),
        };
        let refs = agg.references(&proc)?;
        self.lock_references(&refs)?;
        w.insert_with_defaults(&proc, ns.oid)?;
        w.insert(&agg)?;
        let owner = ObjectAddress::procedure(oid);
        w.record_dependency(
            owner,
            ObjectAddress::namespace(ns.oid),
            DependencyKind::Normal,
        )?;
        for dep in DependencyEdge::references(owner, &refs, None)? {
            w.record_dependency(dep.dependent, dep.referenced, dep.kind)?;
        }
        Ok(())
    }
}
