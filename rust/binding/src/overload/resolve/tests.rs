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

use super::{
    function_candidates, operator, ArgumentConversion, FunctionCatalog, FunctionMatch, ResolutionError,
};
use sql_types::postgres::{
    builtins::{procedure, CASTS},
    routines::{routine, CallName, Cast, Routine},
    Oid,
};

/// Only a plain call without star, DISTINCT or OVER permits a type name.
fn function<C: FunctionCatalog + ?Sized>(
    catalog: &C,
    name: &str,
    inputs: &[Option<Oid>],
    allow_type_name: bool,
) -> Result<FunctionMatch, ResolutionError<C::Error>> {
    let candidates = catalog.candidates(CallName::Function(name), inputs)?;
    function_candidates(catalog, name, inputs, allow_type_name, candidates)
}

/// Supply only the visible signatures. Deliberately prefer numeric over float8
/// so that reading static type preferences instead of the snapshot is observable.
struct Catalog(&'static [Oid]);

impl FunctionCatalog for Catalog {
    type Error = &'static str;

    fn candidates(
        &self,
        name: CallName<'_>,
        _: &[Option<Oid>],
    ) -> Result<Vec<Routine>, Self::Error> {
        if matches!(name, CallName::Function("unreadable")) {
            return Err("snapshot failed");
        }
        Ok(self.0.iter().map(|&oid| routine(oid).unwrap()).collect())
    }

    fn cast(&self, from: Oid, to: Oid) -> Result<Option<Cast>, Self::Error> {
        Ok(CASTS
            .iter()
            .find(|cast| cast.source == from && cast.target == to)
            .copied())
    }

    fn preference(&self, oid: Oid) -> Result<(u8, bool), Self::Error> {
        Ok((oid.category().as_bytes()[0], oid == Oid::NUMERIC))
    }

    fn lookup_type(&self, _: &str) -> Result<Option<Oid>, Self::Error> {
        Ok(None)
    }
}

#[test]
fn snapshot_preference_selects_both_the_routine_and_its_cast() {
    let catalog = Catalog(&[procedure::SQRT_FLOAT8, procedure::SQRT_NUMERIC]);
    let FunctionMatch::Routine(selected) =
        function(&catalog, "sqrt", &[Some(Oid::INT4)], true).unwrap()
    else {
        panic!("expected a routine")
    };
    assert_eq!(selected.routine.oid, procedure::SQRT_NUMERIC);
    let cast = catalog.cast(Oid::INT4, Oid::NUMERIC).unwrap().unwrap();
    assert_eq!(selected.conversions, [ArgumentConversion::Cast(cast)]);
}

#[test]
fn known_input_breaks_a_tie_without_changing_the_unknown_argument() {
    // Only the int8 overload permits implicit conversion from int4.
    let catalog = Catalog(&[procedure::INT42PL, procedure::INT48PL]);
    let selected = operator(&catalog, "+", &[Some(Oid::INT4), None]).unwrap();
    assert_eq!(selected.routine.oid, procedure::INT48PL);
    assert_eq!(
        selected.conversions,
        [
            ArgumentConversion::Exact,
            ArgumentConversion::Unknown(Oid::INT8),
        ]
    );
}

#[test]
fn an_unknown_category_conflict_cancels_the_entire_preference_pass() {
    // The first position favors text, but the second has conflicting categories.
    let catalog = Catalog(&[procedure::SUBSTR_TEXT_INT4, procedure::BOOLEQ]);
    assert_eq!(
        function(&catalog, "overloaded", &[None, None], false),
        Err(ResolutionError::Ambiguous)
    );
}

#[test]
fn a_missing_signature_is_distinct_from_a_catalog_failure_or_missing_kernel() {
    let empty = Catalog(&[]);
    assert_eq!(
        function(&empty, "missing", &[], true),
        Err(ResolutionError::Undefined)
    );
    assert_eq!(
        function(&empty, "unreadable", &[], true),
        Err(ResolutionError::Catalog("snapshot failed"))
    );
    let catalog = Catalog(&[
        procedure::JSONB_DELETE_INT4,
        procedure::JSONB_DELETE_TEXT_ARRAY,
    ]);
    let FunctionMatch::Routine(selected) =
        function(&catalog, "jsonb_delete", &[Some(Oid::JSONB), Some(Oid::INT4)], true).unwrap()
    else {
        panic!("expected a routine")
    };
    assert_eq!(selected.routine.oid, procedure::JSONB_DELETE_INT4);
    // Referential triggers have catalog signatures but no scalar implementation.
    let missing_kernel = Catalog(&[procedure::RI_FKEY_CHECK_INS]);
    assert_eq!(
        function(&missing_kernel, "RI_FKey_check_ins", &[], true),
        Err(ResolutionError::Unsupported)
    );
}

#[test]
fn range_equality_resolves_to_the_executable_polymorphic_routine() {
    let catalog = Catalog(&[procedure::RANGE_EQ]);
    let args = [Some(Oid::INT4_RANGE), Some(Oid::INT4_RANGE)];
    let FunctionMatch::Routine(selected) = function(&catalog, "range_eq", &args, true).unwrap()
    else {
        panic!("expected a routine")
    };
    assert_eq!(selected.routine.oid, procedure::RANGE_EQ);
    assert_eq!(selected.routine.result, Oid::BOOL);
}

#[test]
fn a_polymorphic_argument_requires_no_type_inference() {
    let catalog = Catalog(&[procedure::PG_TYPEOF]);
    let FunctionMatch::Routine(selected) = function(&catalog, "pg_typeof", &[None], true).unwrap()
    else {
        panic!("expected a routine")
    };
    assert_eq!(selected.conversions, [ArgumentConversion::Any]);
}
