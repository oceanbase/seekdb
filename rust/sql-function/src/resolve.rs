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

use sql_types::postgres::{
    routines::{CallName, Cast, Coercion, Routine},
    Oid,
};

/// The caller supplies the same snapshot used to bind the arguments.
pub trait FunctionCatalog {
    type Error;

    fn candidates(
        &self,
        name: CallName<'_>,
        inputs: &[Option<Oid>],
    ) -> Result<Vec<Routine>, Self::Error>;
    fn cast(&self, from: Oid, to: Oid) -> Result<Option<Cast>, Self::Error>;
    /// pg_type.typcategory and pg_type.typispreferred.
    fn preference(&self, oid: Oid) -> Result<(u8, bool), Self::Error>;
    fn lookup_type(&self, name: &str) -> Result<Option<Oid>, Self::Error>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum ResolutionError<E> {
    Catalog(E),
    Undefined,
    Ambiguous,
    Unsupported,
}

impl<E> From<E> for ResolutionError<E> {
    fn from(error: E) -> Self {
        Self::Catalog(error)
    }
}

/// A plain one-argument call can also designate a type conversion.
#[derive(Debug, PartialEq, Eq)]
pub enum FunctionMatch {
    Routine(ResolvedFunction),
    TypeCast(Oid),
}

#[derive(Debug, PartialEq, Eq)]
pub struct ResolvedFunction {
    pub routine: Routine,
    /// One action per input, including each expanded variadic argument.
    pub conversions: Vec<ArgumentConversion>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgumentConversion {
    /// A polymorphic argument retains its actual type.
    Any,
    Exact,
    /// Let the binder type the literal or parameter at this position.
    Unknown(Oid),
    /// The specific pg_cast edge selected while ranking this signature.
    Cast(Cast),
}

/// Only a plain call without star, DISTINCT or OVER permits a type name.
pub fn function<C: FunctionCatalog + ?Sized>(
    catalog: &C,
    name: &str,
    inputs: &[Option<Oid>],
    allow_type_name: bool,
) -> Result<FunctionMatch, ResolutionError<C::Error>> {
    let candidates = catalog.candidates(CallName::Function(name), inputs)?;
    // An exact pg_proc signature precedes the type-name form of a cast.
    if let (true, [input]) = (allow_type_name, inputs) {
        let exact = candidates
            .iter()
            .any(|candidate| candidate.args.first().copied() == *input);
        if !exact {
            if let Some(target) = catalog.lookup_type(name)?.filter(|target| !target.pseudo()) {
                return Ok(FunctionMatch::TypeCast(target));
            }
        }
    }
    select(catalog, inputs, candidates).map(FunctionMatch::Routine)
}

/// The snapshot resolves operator symbols, including unary operators, to
/// candidates that retain both the operator and implementing procedure OIDs.
pub fn operator<C: FunctionCatalog + ?Sized>(
    catalog: &C,
    symbol: &str,
    inputs: &[Option<Oid>],
) -> Result<ResolvedFunction, ResolutionError<C::Error>> {
    let candidates = catalog.candidates(CallName::Operator(symbol), inputs)?;
    select(catalog, inputs, candidates)
}

fn implicit_cast<C: FunctionCatalog + ?Sized>(
    catalog: &C,
    from: Oid,
    to: Oid,
) -> Result<Option<Cast>, C::Error> {
    Ok(catalog
        .cast(from, to)?
        .filter(|cast| cast.context == Coercion::Implicit))
}

/// PostgreSQL func_select_candidate evaluates all unknown positions against
/// the same candidate set. A category conflict cancels the entire pass.
fn prefer_unknown_arguments<C: FunctionCatalog + ?Sized>(
    catalog: &C,
    inputs: &[Option<Oid>],
    candidates: &mut Vec<ResolvedFunction>,
) -> Result<(), C::Error> {
    let mut keep = vec![true; candidates.len()];
    for (index, input) in inputs.iter().enumerate() {
        if input.is_some() {
            continue;
        }
        let preferences = candidates
            .iter()
            .map(|candidate| catalog.preference(candidate.routine.argument_type(index)))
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
fn prefer_known_type<C: FunctionCatalog + ?Sized>(
    catalog: &C,
    inputs: &[Option<Oid>],
    candidates: &mut Vec<ResolvedFunction>,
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
                if target != first && implicit_cast(catalog, first, target)?.is_none() {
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

fn hidden_by_fixed_signature(routine: Routine, candidates: &[Routine], arity: usize) -> bool {
    // A fixed signature hides an identical variadic expansion in the same namespace.
    routine.expands_variadic()
        && candidates.iter().any(|other| {
            !other.expands_variadic()
                && other.args.len() == arity
                && other
                    .args
                    .iter()
                    .enumerate()
                    .all(|(index, &target)| target == routine.argument_type(index))
        })
}

fn select<C: FunctionCatalog + ?Sized>(
    catalog: &C,
    inputs: &[Option<Oid>],
    candidates: Vec<Routine>,
) -> Result<ResolvedFunction, ResolutionError<C::Error>> {
    let mut best = (0, 0);
    let mut matches = Vec::new();
    'candidate: for &routine in &candidates {
        if !routine.accepts_arity(inputs.len()) {
            return Err(ResolutionError::Unsupported);
        }
        if hidden_by_fixed_signature(routine, &candidates, inputs.len()) {
            continue;
        }
        let mut score = (0, 0);
        let mut conversions = Vec::with_capacity(inputs.len());
        for (index, &source) in inputs.iter().enumerate() {
            let target = routine.argument_type(index);
            conversions.push(match source {
                _ if target == Oid::ANY => ArgumentConversion::Any,
                None => ArgumentConversion::Unknown(target),
                Some(from) if from == target => {
                    score.0 += 1;
                    ArgumentConversion::Exact
                }
                Some(from) => {
                    let Some(cast) = implicit_cast(catalog, from, target)? else {
                        continue 'candidate;
                    };
                    if catalog.preference(target)? == (catalog.preference(from)?.0, true) {
                        score.1 += 1;
                    }
                    ArgumentConversion::Cast(cast)
                }
            });
        }
        if score > best {
            matches.clear();
            best = score;
        }
        if score == best {
            matches.push(ResolvedFunction {
                routine,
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
    let routine = selected.routine;
    if !routine.executable
        || !routine.result.supports_value()
        || routine
            .args
            .iter()
            .any(|argument| !argument.supports_value())
    {
        return Err(ResolutionError::Unsupported);
    }
    Ok(selected)
}
