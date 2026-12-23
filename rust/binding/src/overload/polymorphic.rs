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

//! Check candidate consistency before overload ranking. Only the winner must
//! supply enough information to instantiate every polymorphic parameter.

use super::{allowed, Builtins, Coercion, Diagnostic, Oid, Signature, SqlState};
use query::{Candidate, Expr, FunctionBody};
use sql_function::resolve::Signature as _;
use sql_types::postgres::polymorphic::{Family, PolymorphicTypes};
use sql_types::SqlType;

fn agree(slot: &mut Oid, actual: Oid) -> bool {
    if *slot == Oid::INVALID {
        *slot = actual;
    }
    *slot == actual
}

fn common_type(catalog: &dyn Builtins, values: &[Oid]) -> error::Result<Option<Oid>> {
    let Some((&first, rest)) = values.split_first() else {
        return Ok(Some(Oid::TEXT));
    };
    let mut target = first;
    for &next in rest {
        if next == target {
            continue;
        }
        let (category, preferred) = catalog.preference(target)?;
        if category != catalog.preference(next)?.0 {
            return Ok(None);
        }
        if !preferred
            && allowed(catalog, target, next, Coercion::Implicit)?
            && !allowed(catalog, next, target, Coercion::Implicit)?
        {
            target = next;
        }
    }
    for &ty in values {
        if !allowed(catalog, ty, target, Coercion::Implicit)? {
            return Ok(None);
        }
    }
    Ok(Some(target))
}

impl Signature {
    pub(super) fn check_types(
        &mut self,
        catalog: &dyn Builtins,
        inputs: &[Option<Oid>],
        values: &[Expr],
    ) -> error::Result<bool> {
        let Candidate::Sql(def) = &self.0 else {
            return Ok(true);
        };
        if !self.accepts(values.len()) || (self.1.is_none() && def.variadic != Oid::INVALID && values.len() != def.args.len()) {
            return Ok(false);
        }
        let range_sql=matches!(def.body,FunctionBody::SqlQuery{..}) && def.args.iter().any(|ty|
            matches!(ty.oid(),Oid::ANY_RANGE|Oid::ANY_MULTIRANGE|Oid::ANYCOMPATIBLERANGE|Oid::ANYCOMPATIBLEMULTIRANGE));
        if (!def.uses_block() && !range_sql) || !def.args.iter().any(|ty| ty.oid().family().is_some()) {
            return Ok(true);
        }

        let mut types = PolymorphicTypes::default();
        let mut compatible = Vec::new();
        let mut range_subtype = None;
        let mut nonarray = false;
        let mut compatible_nonarray = false;
        let mut has_compatible = false;
        for (index, &input) in inputs.iter().enumerate() {
            let declared = self.input_type(index);
            let Some(family) = declared.family() else {
                continue;
            };
            has_compatible |= family == Family::Compatible;
            nonarray |= declared == Oid::ANYNONARRAY;
            compatible_nonarray |= declared == Oid::ANYCOMPATIBLENONARRAY;
            let Some(actual) = input else { continue };
            let slot = match family {
                Family::Exact => &mut types.exact,
                Family::Compatible => &mut types.compatible,
            };
            let element = match declared {
                Oid::ANYARRAY | Oid::ANYCOMPATIBLEARRAY => {
                    if family == Family::Exact && !agree(&mut slot.array, actual) {
                        return Ok(false);
                    }
                    if actual == Oid::ANYARRAY && declared == Oid::ANYARRAY {
                        continue;
                    }
                    let Some(element) = actual
                        .array_element()
                        .or_else(|| values[index].sql_type()?.record_element())
                    else {
                        return Ok(false);
                    };
                    element
                }
                Oid::ANY_RANGE | Oid::ANYCOMPATIBLERANGE | Oid::ANY_MULTIRANGE | Oid::ANYCOMPATIBLEMULTIRANGE => {
                    let range=if matches!(declared,Oid::ANY_MULTIRANGE | Oid::ANYCOMPATIBLEMULTIRANGE){
                        let Some(owner)=catalog.multirange_owner(actual)? else{return Ok(false)};
                        if !agree(&mut slot.multirange,actual){return Ok(false)}
                        owner
                    }else{actual};
                    let Some(subtype)=catalog.range_subtype(range)? else{return Ok(false)};
                    if let Some(multi)=catalog.multirange_type(range)?{slot.multirange=multi;}
                    if !agree(&mut slot.range, range) {
                        return Ok(false);
                    }
                    if family == Family::Compatible {
                        range_subtype = Some(subtype);
                    }
                    subtype
                }
                Oid::ANYENUM if !values[index].sql_type().is_some_and(|ty| ty.is_named_enum()) => {
                    return Ok(false);
                }
                _ => actual,
            };
            if family == Family::Compatible {
                compatible.push(element);
            } else if !agree(&mut types.exact.element, element) {
                return Ok(false);
            }
        }
        if nonarray && types.exact.element.array_element().is_some() {
            return Ok(false);
        }
        if has_compatible {
            let Some(common) = common_type(catalog, &compatible)? else {
                return Ok(false);
            };
            if (compatible_nonarray && common.array_element().is_some())
                || range_subtype.is_some_and(|ty| ty != common)
            {
                return Ok(false);
            }
            types.compatible.element = common;
        }
        self.2 = Some(types);
        Ok(true)
    }
}

pub(super) fn specialize(
    catalog: &dyn Builtins,
    def: &mut query::SqlFunction,
    mut types: PolymorphicTypes,
    name: &str,
) -> error::Result<()> {
    let outputs = match &def.body {
        FunctionBody::Block { outputs, .. } | FunctionBody::SqlQuery{outputs,..} => outputs.as_slice(),
        _ => &[],
    };
    if types.exact.array == Oid::ANYARRAY {
        if def.result.oid().family() == Some(Family::Exact) && def.result.oid() != Oid::ANYARRAY
            || def
                .args
                .iter()
                .filter(|ty| ty.oid().family() == Some(Family::Exact))
                .count()
                > 1
        {
            return Err(Diagnostic::error(
                SqlState::DATATYPE_MISMATCH,
                r#"cannot determine element type of "anyarray" argument"#,
            )
            .into());
        }
        let call = def.routine_call().ok_or_else(sql_error::unsupported)?;
        return Err(catalog.unresolved_routine_argument(call, name, types.exact.array));
    }
    for oid in def
        .args
        .iter()
        .map(SqlType::oid)
        .chain([def.result.oid()])
        .chain(outputs.iter().map(|(_, oid)| *oid))
    {
        if types.resolve(oid) != Oid::INVALID {
            continue;
        }
        let family = match oid.family() {
            Some(Family::Exact) => &mut types.exact,
            Some(Family::Compatible) => &mut types.compatible,
            None => continue,
        };
        if family.element == Oid::INVALID {
            return Err(Diagnostic::error(
                SqlState::DATATYPE_MISMATCH,
                "could not determine polymorphic type because input has type unknown",
            )
            .into());
        }
        if matches!(oid, Oid::ANY_RANGE | Oid::ANYCOMPATIBLERANGE | Oid::ANY_MULTIRANGE | Oid::ANYCOMPATIBLEMULTIRANGE) {
            return Err(Diagnostic::error(
                SqlState::DATATYPE_MISMATCH,
                format!(
                    "could not determine polymorphic type {} because input has type unknown",
                    oid.name()
                ),
            )
            .into());
        }
        let element = family.element;
        let array = if element.is_builtin() {
            element.array_type()
        } else {
            catalog.array_type_oid(element)?
        };
        let Some(array) = array else {
            return Err(Diagnostic::error(
                SqlState::UNDEFINED_OBJECT,
                format!(
                    "could not find array type for data type {}",
                    catalog.type_label(element)?
                ),
            )
            .into());
        };
        family.array = array;
    }
    def.specialize(types, |oid| catalog.declaration(oid))
}
