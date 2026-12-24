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

//! Resolve pg_proc entries for direct calls, regproc, and dependent catalog objects.

use super::*;
use ::sql_types::postgres::{
    builtins::{procedure, ProcedureSignature},
    routines::{routine, NullBehavior},
};

impl Resolver<'_, '_> {
    pub(super) fn builtin_candidates(
        self,
        name: &str,
        args: &[Option<Oid>],
    ) -> Result<Vec<Routine>> {
        if let Some(known) = args.iter().copied().collect::<Option<Vec<_>>>() {
            if let Some(row) = self
                .reader
                .procedure_by_signature(name, &known, PG_CATALOG)?
            {
                if procedure::signature(row.oid).is_some_and(|entry| entry.support_only) {
                    return Ok(Vec::new());
                }
                return Ok(vec![self.validate_procedure(row)?]);
            }
        }
        self.reader
            .procedures_named(name)?
            .into_iter()
            .filter(|row| {
                row.pronamespace == PG_CATALOG
                    && ((row.pronargs - row.pronargdefaults..=row.pronargs).contains(&(args.len() as i64))
                    || (row.provariadic != Oid::INVALID && row.pronargs < args.len() as i64))
                    && procedure::signature(row.oid).is_none_or(|entry| !entry.support_only)
            })
            .map(|row| self.validate_procedure(row))
            .collect()
    }

    /// Build display labels once per statement. Names shared with user
    /// routines need the same search-path lookup as a single regproc.
    pub fn procedure_labels(self) -> Result<std::collections::BTreeMap<Oid, String>> {
        let rows = self.reader.all::<Proc>()?;
        let mut counts = std::collections::HashMap::new();
        let mut user_names = std::collections::HashSet::new();
        for row in &rows {
            *counts.entry(row.proname.as_str()).or_insert(0usize) += 1;
            if row.pronamespace != PG_CATALOG {
                user_names.insert(row.proname.as_str());
            }
        }
        let mut labels = std::collections::BTreeMap::new();
        for row in &rows {
            let name = row.proname.as_str();
            let label = if user_names.contains(name) {
                self.procedure_label(row.oid)?
            } else if counts[name] > 1 {
                format!("pg_catalog.{}", identifier::quote(row.proname.clone()))
            } else {
                row.unqualified_label()
            };
            labels.insert(row.oid, label);
        }
        Ok(labels)
    }

    fn check_signature(self, row: &Proc, signature: &ProcedureSignature) -> Result<()> {
        let args = signature.args();
        let ProcedureSignature {
            result,
            kind,
            variadic,
            ..
        } = *signature;
        let defaults = sql_types::postgres::routines::trailing_defaults(row.oid);
        if row.prokind != kind
            || row.provariadic != variadic
            || row.proisstrict != i64::from(signature.null_behavior.is_strict())
            || row.provolatile != signature.volatility
            || row.prorettype != result
            || row.proargtypes != argument_vector(args)
            || row.pronargs != args.len() as i64
            || row.pronargdefaults != defaults.len() as i64
            || row.proargdefaults != (!defaults.is_empty()).then(|| query::codec::encode_builtin_defaults(defaults))
            || row.prosqlbody.is_some()
            || row.prolang != Oid(12)
            || row.proretset != i64::from(routine(row.oid).is_some_and(Routine::returns_set))
            || row.pronamespace != crate::bootstrap::builtin_namespace(row.oid)
        {
            return Err(Error::InvalidCatalog);
        }
        // Type references must resolve in this snapshot, even on an exact
        // signature hit where overload resolution never probes pg_type.
        for (index, &oid) in args.iter().chain([&result]).enumerate() {
            if !args[..index].contains(&oid) && self.type_definition(oid)?.is_none() {
                return Err(Error::InvalidCatalog);
            }
        }
        Ok(())
    }

    pub(super) fn validate_procedure(self, row: Proc) -> Result<Routine> {
        if row.prokind == ProcedureKind::Aggregate && row.user_defined() {
            use ::sql_types::postgres::routines::{Implementation, ResultCollation, ResultNullability};
            let agg = self.reader.require::<Aggregate>(row.oid)?;
            let support = self.aggregate_support_signature(agg.aggtransfn)?;
            let input = Oid(row.proargtypes.parse().map_err(|_| Error::InvalidCatalog)?);
            let base = self.domain_type(input)?.map_or(input, |ty| ty.base_type().oid());
            if !matches!(agg.aggtransfn, procedure::INT4PL | procedure::INT4_SUM)
                || row.pronargs != 1 || row.prosrc != "aggregate_dummy" || row.proretset != 0
                || row.prorettype != support.result || support.args() != [row.prorettype, base]
            {
                return Err(Error::InvalidCatalog);
            }
            // The SQL identity comes from pg_proc. Only the static transition
            // signature is needed for the kernel's input and state types.
            return Ok(Routine {
                oid: row.oid, name: "aggregate_dummy", implementation: Implementation::Builtin,
                kind: row.prokind, variadic: Oid::INVALID, operator: None, args: &support.args()[1..],
                result: row.prorettype, executable: true, null_behavior: NullBehavior::CalledOnNullInput,
                volatility: row.provolatile, nullability: ResultNullability::Always,
                collation: ResultCollation::FromArguments, comparison: None,
            });
        }
        let function = routine(row.oid).ok_or(Error::InvalidCatalog)?;
        self.check_signature(
            &row,
            procedure::signature(row.oid).ok_or(Error::InvalidCatalog)?,
        )?;
        Ok(Routine {
            null_behavior: if row.proisstrict == 1 {
                NullBehavior::Strict
            } else {
                NullBehavior::CalledOnNullInput
            },
            volatility: row.provolatile,
            ..function
        })
    }

    /// Always validate the visible declaration, even for a known implementation OID.
    pub(super) fn procedure_by_oid(self, oid: Oid) -> Result<Routine> {
        self.validate_procedure(self.reader.require::<Proc>(oid)?)
    }

    /// Internal support procedures and ordinary functions used as transitions
    /// share the same signature checks, independent of the execution protocol.
    pub fn aggregate_support_signature(self, oid: Oid) -> Result<&'static ProcedureSignature> {
        let signature = procedure::signature(oid).ok_or(Error::InvalidCatalog)?;
        let row = self.reader.require::<Proc>(oid)?;
        self.check_signature(&row, signature)?;
        if row.prokind != ProcedureKind::Function || row.provariadic != signature.variadic {
            return Err(Error::InvalidCatalog);
        }
        Ok(signature)
    }
}
