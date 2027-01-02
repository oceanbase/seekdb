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

//! Exact integer projections from JSONB. Other scalars and all failed
//! conversions stay on the normal expression path for SQL diagnostics.
use super::{Error, EvalContext, JsonVariables, Oid, PhysicalExpr, PhysicalExprKind, ScalarValue};
use sql_types::postgres::builtins::procedure::*;

pub struct JsonInteger {
    document: usize,
    lookup: Lookup,
    target: Oid,
}

enum Lookup {
    Field(Box<[u8]>),
    First { path: Path, vars: JsonVariables },
}

enum Path {
    Column(usize),
    Constant(ScalarValue),
}

impl PhysicalExpr {
    pub fn json_integer(&self) -> Option<JsonInteger> {
        let target = self.result_type().oid();
        if !matches!(target, Oid::INT2 | Oid::INT4 | Oid::INT8) || self.result_type().is_domain() {
            return None;
        }
        let input = match self.kind() {
            PhysicalExprKind::Convert { input } => input,
            PhysicalExprKind::Call {
                function,
                arguments,
                ..
            } if matches!(
                function.oid(),
                INT2_FROM_JSONB | INT4_FROM_JSONB | INT8_FROM_JSONB
            ) =>
            {
                let [input] = arguments.as_ref() else {
                    return None;
                };
                input
            }
            _ => return None,
        };
        let PhysicalExprKind::Call {
            function,
            arguments,
            ..
        } = input.kind()
        else {
            return None;
        };
        let (doc, args) = arguments.split_first()?;
        let document = doc.input_slot()?.0;
        let lookup = match (function.oid(), args) {
            (JSONB_OBJECT_FIELD_TEXT | JSONB_OBJECT_FIELD, [key]) => {
                let PhysicalExprKind::Constant(key) = key.kind() else {
                    return None;
                };
                Lookup::Field(key.as_bytes().ok()??.into())
            }
            (JSONB_PATH_QUERY_FIRST | JSONB_PATH_QUERY_FIRST_TZ, [path, rest @ ..]) => {
                let vars = match rest {
                    [] => JsonVariables::default(),
                    [vars, silent] => {
                        let PhysicalExprKind::Constant(vars) = vars.kind() else {
                            return None;
                        };
                        let PhysicalExprKind::Constant(silent) = silent.kind() else {
                            return None;
                        };
                        if vars.is_null() || silent.is_null() {
                            return None;
                        }
                        JsonVariables::packed(vars.clone())
                    }
                    _ => return None,
                };
                let path = match path.kind() {
                    PhysicalExprKind::Constant(value) => Path::Constant(value.clone()),
                    _ => Path::Column(path.input_slot()?.0),
                };
                Lookup::First { path, vars }
            }
            _ => return None,
        };
        Some(JsonInteger {
            document,
            lookup,
            target,
        })
    }
}

impl JsonInteger {
    pub fn project<'a>(
        &self,
        get: impl Fn(usize) -> Option<&'a ScalarValue>,
        ctx: EvalContext<'_>,
    ) -> Result<Option<ScalarValue>, Error> {
        let Some(doc) = get(self.document) else {
            return Ok(None);
        };
        let raw = match &self.lookup {
            Lookup::Field(key) => {
                let Some(data) = doc.packed_json(Oid::JSONB) else {
                    return Ok(None);
                };
                let Ok(root) = json::postgres::jsonb::Node::root(data) else {
                    return Ok(None);
                };
                let Ok(Some(node)) = root.member(key) else {
                    return Ok(None);
                };
                node.scalar().ok().flatten()
            }
            Lookup::First { path, vars } => {
                let path = match path {
                    Path::Constant(path) => path,
                    Path::Column(slot) => {
                        let Some(path) = get(*slot) else {
                            return Ok(None);
                        };
                        path
                    }
                };
                if doc.is_null() || path.is_null() {
                    return Ok(Some(ScalarValue::NULL));
                }
                vars.input(doc, path).first_scalar(ctx.functions)?
            }
        };
        let Some(raw) = raw else { return Ok(None) };
        Ok(match self.target {
            _ if raw == "null" => Some(ScalarValue::NULL),
            Oid::INT2 => raw.parse().ok().map(ScalarValue::smallint),
            Oid::INT4 => raw.parse().ok().map(ScalarValue::integer),
            Oid::INT8 => raw.parse().ok().map(ScalarValue::bigint),
            _ => None,
        })
    }
}
