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

//! Resolve function and operator overloads using only snapshot metadata and
//! input type OIDs. None denotes an unknown literal or untyped parameter.

use crate::catalog::FunctionCatalog;

mod coercion;
pub(super) use coercion::{common_candidate, compatible_array, conversion_path, ConversionPath};

use sql_types::postgres::{
    builtins::procedure::{ARRAY_APPEND, ARRAY_PREPEND, UNNEST},
    routines::{CallName, Cast, Coercion, Routine},
    Oid,
};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ResolutionError<E> {
    Catalog(E),
    Undefined,
    Ambiguous,
    UnknownPolymorphicType,
    Unsupported,
}

impl<E> From<E> for ResolutionError<E> {
    fn from(error: E) -> Self {
        Self::Catalog(error)
    }
}

/// An overload may have a builtin implementation or a database-local
/// declaration with default arguments. Ranking needs neither executable body.
pub(super) trait Signature: Clone {
    fn builtin(&self) -> Option<Routine>;
    fn accepts(&self, count: usize) -> bool;
    fn expands_variadic(&self) -> bool {
        self.builtin().is_some_and(Routine::expands_variadic)
    }

    fn checked_polymorphic(&self) -> bool {
        false
    }

    fn input_type(&self, index: usize) -> Oid;

    fn category_type(&self, index: usize) -> Oid {
        self.input_type(index)
    }

    // Exact matches use the declared domain. Implicit conversion checks
    // use its base, without giving it an exact match score.
    fn coercion_type(&self, index: usize) -> Oid {
        self.input_type(index)
    }
}

impl Signature for Routine {
    fn builtin(&self) -> Option<Routine> {
        Some(*self)
    }

    fn accepts(&self, count: usize) -> bool {
        self.accepts_arity(count)
    }

    fn input_type(&self, index: usize) -> Oid {
        self.argument_type(index)
    }
}

/// A plain one-argument call can also designate a type conversion.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum FunctionMatch<S = Routine> {
    Routine(ResolvedFunction<S>),
    TypeCast(Oid),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ResolvedFunction<S = Routine> {
    pub(super) routine: S,
    /// One action per input, including each expanded variadic argument.
    pub(super) conversions: Vec<ArgumentConversion>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ArgumentConversion {
    /// A polymorphic argument retains its actual type.
    Any,
    Exact,
    /// Let the binder type the literal or parameter at this position.
    Unknown(Oid),
    /// The specific pg_cast edge selected while ranking this signature.
    Cast(Cast),
    /// A derived array conversion or binary-compatible relabel.
    Derived(Oid),
}

/// Resolve all visible signatures together after applying the search path.
pub(super) fn function_candidates<C: FunctionCatalog + ?Sized, S: Signature>(
    catalog: &C,
    name: &str,
    inputs: &[Option<Oid>],
    allow_type_name: bool,
    candidates: Vec<S>,
) -> Result<FunctionMatch<S>, ResolutionError<C::Error>> {
    // An exact pg_proc signature precedes the type-name form of a cast.
    if let (true, [input]) = (allow_type_name, inputs) {
        let exact = candidates
            .iter()
            .any(|candidate| candidate.accepts(1) && Some(candidate.input_type(0)) == *input);
        if !exact {
            if let Some(target) = catalog.lookup_type(name)?.filter(|target| !target.pseudo()) {
                return Ok(FunctionMatch::TypeCast(target));
            }
        }
    }
    select(catalog, inputs, candidates, false).map(FunctionMatch::Routine)
}

/// The snapshot resolves operator symbols, including unary operators, to
/// candidates that retain both the operator and implementing procedure OIDs.
pub(super) fn operator<C: FunctionCatalog + ?Sized>(
    catalog: &C,
    symbol: &str,
    inputs: &[Option<Oid>],
) -> Result<ResolvedFunction, ResolutionError<C::Error>> {
    let candidates = catalog.candidates(CallName::Operator(symbol), inputs)?;
    select(catalog, inputs, candidates, true)
}

/// PostgreSQL func_select_candidate evaluates all unknown positions against
/// the same candidate set. A category conflict cancels the entire pass.
fn prefer_unknown_arguments<C: FunctionCatalog + ?Sized, S: Signature>(
    catalog: &C,
    inputs: &[Option<Oid>],
    candidates: &mut Vec<ResolvedFunction<S>>,
) -> Result<(), C::Error> {
    let mut keep = vec![true; candidates.len()];
    for (index, input) in inputs.iter().enumerate() {
        if input.is_some() {
            continue;
        }
        let preferences = candidates
            .iter()
            .map(|candidate| catalog.preference(candidate.routine.category_type(index)))
            .collect::<Result<Vec<_>, _>>()?;
        let category = if preferences.iter().any(|&(category, _)| category == b'S') {
            b'S'
        } else if preferences
            .iter()
            .all(|&(category, _)| category == preferences[0].0)
        {
            preferences[0].0
        } else {
            return Ok(());
        };
        let preferred = preferences.contains(&(category, true));
        for (retain, preference) in keep.iter_mut().zip(preferences) {
            *retain &= preference == (category, preferred);
        }
    }
    if keep.iter().any(|&retain| retain) {
        let mut keep = keep.into_iter();
        candidates.retain(|_| keep.next().unwrap());
    }
    Ok(())
}

/// If all known arguments have the same type, try it at the unknown
/// positions to break a tie. This does not change the actual conversions.
fn prefer_known_type<C: FunctionCatalog + ?Sized, S: Signature>(
    catalog: &C,
    inputs: &[Option<Oid>],
    candidates: &mut Vec<ResolvedFunction<S>>,
) -> Result<(), C::Error> {
    let mut known = inputs.iter().flatten().copied();
    let Some(first) = known.next() else {
        return Ok(());
    };
    if known.any(|oid| oid != first) {
        return Ok(());
    }
    let mut viable = Vec::new();
    'candidate: for (position, candidate) in candidates.iter().enumerate() {
        for &conversion in &candidate.conversions {
            if let ArgumentConversion::Unknown(target) = conversion {
                if target != first && conversion_path(catalog, first, target, Coercion::Implicit)?.is_none() {
                    continue 'candidate;
                }
            }
        }
        viable.push(position);
    }
    if let [winner] = viable.as_slice() {
        candidates.swap(0, *winner);
        candidates.truncate(1);
    }
    Ok(())
}

fn hidden_by_fixed_signature<S: Signature>(routine: &S, candidates: &[S], arity: usize) -> bool {
    // A fixed signature hides an identical variadic expansion in the same namespace.
    routine.expands_variadic()
        && candidates.iter().any(|other| {
            !other.expands_variadic()
                && other.accepts(arity)
                && (0..arity).all(|index| other.input_type(index) == routine.input_type(index))
        })
}

fn select<C: FunctionCatalog + ?Sized, S: Signature>(
    catalog: &C,
    inputs: &[Option<Oid>],
    candidates: Vec<S>,
    is_operator: bool,
) -> Result<ResolvedFunction<S>, ResolutionError<C::Error>> {
    let mut best = (0, 0);
    let mut matches = Vec::new();
    'candidate: for routine in &candidates {
        if !routine.accepts(inputs.len()) {
            return Err(ResolutionError::Unsupported);
        }
        if hidden_by_fixed_signature(routine, &candidates, inputs.len()) {
            continue;
        }
        if let Some(proc) = routine.builtin().filter(|p| p.args.contains(&Oid::ANYCOMPATIBLEARRAY)) {
            if compatible_array(catalog, proc.args, inputs)?.is_none() {
                continue;
            }
        }
        let mut enum_type = None;
        for (index, ty) in inputs.iter().copied().enumerate() {
            if routine.input_type(index) != Oid::ANYENUM { continue; }
            if let Some(ty) = ty {
                if ty.is_builtin() || catalog.preference(ty)?.0 != b'E' || catalog.base_type_oid(ty)? != ty
                    || enum_type.replace(ty).is_some_and(|other| other != ty)
                {
                    continue 'candidate;
                }
            }
        }
        // Resolve the exact range family before ranking. Both sides of a
        // mixed operator must belong to the same pg_range row.
        let mut family = None;
        if routine.builtin().is_some_and(|p| {
            p.args.iter().any(|t| matches!(*t, Oid::ANY_RANGE | Oid::ANY_MULTIRANGE))
        }) {
            for (i, &ty) in inputs.iter().enumerate() {
                let Some(ty) = ty else { continue };
                let range = match routine.input_type(i) {
                    Oid::ANY_RANGE => ty,
                    Oid::ANY_MULTIRANGE => {
                        let Some(range) = catalog.multirange_owner(ty)? else { continue 'candidate };
                        range
                    }
                    _ => continue,
                };
                let Some(subtype) = catalog.range_subtype(range)? else { continue 'candidate };
                if family.replace((range, subtype)).is_some_and(|f| f != (range, subtype)) {
                    continue 'candidate;
                }
            }
            if family.is_none() {
                if candidates.len() == 1 && inputs.iter().all(Option::is_none)
                    && routine.builtin().is_some_and(|p| p.comparison.is_some())
                {
                    return Err(ResolutionError::UnknownPolymorphicType);
                }
                continue 'candidate;
            }
        }
        let mut array = None;
        let mut range = None;
        let mut score = (0, 0);
        let mut conversions = Vec::with_capacity(inputs.len());
        for (index, &source) in inputs.iter().enumerate() {
            let target = routine.input_type(index);
            conversions.push(match source {
                _ if routine.checked_polymorphic() && target.family().is_some() => ArgumentConversion::Any,
                _ if family.is_some() && matches!(target, Oid::ANY_RANGE | Oid::ANY_MULTIRANGE | Oid::ANYELEMENT) => {
                    let (range, subtype) = family.unwrap();
                    let actual = match target {
                        Oid::ANY_RANGE => range,
                        Oid::ANYELEMENT => subtype,
                        _ => match source.or_else(|| inputs.iter().flatten().copied().find(|t| t.is_multirange())) {
                            Some(t) => t,
                            None => continue 'candidate,
                        },
                    };
                    if let Some(ty) = source {
                        if ty != actual {
                            continue 'candidate;
                        }
                        ArgumentConversion::Any
                    } else {
                        if inputs.contains(&Some(actual)) {
                            score.1 += 1;
                        }
                        ArgumentConversion::Unknown(actual)
                    }
                }
                Some(ty) if target == Oid::ANY_RANGE => {
                    if catalog.range_subtype(ty)?.is_none()
                        || range.replace(ty).is_some_and(|previous| previous != ty)
                    {
                        continue 'candidate;
                    }
                    ArgumentConversion::Exact
                }
                _ if target == Oid::ANYCOMPATIBLE && is_operator => {
                    let Some(ty) = source else { continue 'candidate };
                    if catalog.element_oid(ty)?.is_some() { continue 'candidate; }
                    ArgumentConversion::Any
                }
                _ if matches!(target, Oid::ANY | Oid::ANYELEMENT | Oid::ANYCOMPATIBLE) => {
                    ArgumentConversion::Any
                }
                _ if target == Oid::ANYNONARRAY => {
                    if let Some(ty) = source {
                        if catalog.element_oid(catalog.base_type_oid(ty)?)?.is_some() { continue 'candidate; }
                    }
                    ArgumentConversion::Any
                }
                _ if matches!(target, Oid::ANYARRAY | Oid::ANYCOMPATIBLEARRAY) => {
                    if let Some(ty) = source {
                        let Some(array_type) = catalog.executable_array(ty)? else { continue 'candidate };
                        if !ty.is_builtin() {
                            // Execution supports different operations on scalar and
                            // structured arrays. Keep this separate from type lookup.
                            let Some(proc) = routine.builtin() else { continue 'candidate };
                            let supported = if target == Oid::ANYCOMPATIBLEARRAY {
                                proc.is_array_position() || matches!(proc.oid, ARRAY_APPEND | ARRAY_PREPEND)
                            } else if proc.renders_array(&array_type) {
                                true
                            } else if array_type.record_element().is_some() {
                                proc.oid == UNNEST
                            } else {
                                proc.compares_arrays()
                            };
                            if !supported { continue 'candidate; }
                        }
                        if target == Oid::ANYARRAY
                            && array.replace(ty).is_some_and(|previous| previous != ty)
                        {
                            continue 'candidate;
                        }
                    }
                    ArgumentConversion::Any
                }
                _ if target == Oid::ANYENUM => {
                    let Some(ty) = enum_type else { continue 'candidate };
                    if source.is_some() { ArgumentConversion::Exact } else { ArgumentConversion::Unknown(ty) }
                }
                // An anonymous row can acquire a named composite descriptor.
                // Keep this below an exact match in the ranking. Field count
                // and conversions are checked after choosing the overload.
                Some(Oid::RECORD) if !target.is_builtin() && catalog.preference(target)?.0 == b'C' => {
                    ArgumentConversion::Derived(target)
                }
                Some(ty) if target == Oid::RECORD && !ty.is_builtin() => {
                    if catalog.preference(ty)?.0 != b'C' { continue 'candidate; }
                    ArgumentConversion::Any
                }
                None => ArgumentConversion::Unknown(target),
                Some(from) if from == target => {
                    score.0 += 1;
                    ArgumentConversion::Exact
                }
                Some(from) => {
                    let target = routine.coercion_type(index);
                    let Some(path) = conversion_path(catalog, from, target, Coercion::Implicit)? else {
                        continue 'candidate;
                    };
                    if catalog.preference(target)? == (catalog.preference(from)?.0, true) {
                        score.1 += 1;
                    }
                    match path {
                        ConversionPath::Catalog(cast) => ArgumentConversion::Cast(cast),
                        ConversionPath::Identity => ArgumentConversion::Exact,
                        _ => ArgumentConversion::Derived(target),
                    }
                }
            });
        }
        // An unknown operand takes the concrete range type of its peer.
        // Different range types can have the same subtype but different bounds.
        if let Some(range) = range {
            for conversion in &mut conversions {
                if *conversion == ArgumentConversion::Unknown(Oid::ANY_RANGE) {
                    *conversion = ArgumentConversion::Unknown(range);
                }
            }
        }
        if score > best {
            matches.clear();
            best = score;
        }
        if score == best {
            matches.push(ResolvedFunction {
                routine: routine.clone(),
                conversions,
            });
        }
    }
    if matches.len() > 1 && inputs.contains(&None) {
        prefer_unknown_arguments(catalog, inputs, &mut matches)?;
        if matches.len() > 1 {
            prefer_known_type(catalog, inputs, &mut matches)?;
        }
    }
    let selected = matches.pop().ok_or(ResolutionError::Undefined)?;
    if !matches.is_empty() {
        return Err(ResolutionError::Ambiguous);
    }
    // Declarations participate in resolution. Only the winner needs a kernel.
    let Some(routine) = selected.routine.builtin() else {
        return Ok(selected);
    };
    // A unary RECORD aggregate retains its argument's field descriptor.
    // The binder checks that the caller really supplies such a layout.
    let record_aggregate = routine.result == Oid::RECORD && routine.args == [Oid::RECORD]
        && routine.kind == sql_types::postgres::routines::ProcedureKind::Aggregate;
    if !routine.executable
        || (!routine.result.supports_value() && !record_aggregate
            && !matches!(routine.implementation,
                sql_types::postgres::routines::Implementation::Session(function)
                    if routine.result == Oid::RECORD && (!function.output_fields().is_empty()
                        || matches!(function, sql_types::postgres::routines::SessionFunction::JsonPopulate { .. }))))
        || routine
            .args
            .iter()
            .any(|argument| *argument != Oid::RECORD && !argument.supports_value())
    {
        return Err(ResolutionError::Unsupported);
    }
    Ok(selected)
}
