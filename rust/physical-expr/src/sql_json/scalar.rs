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
use sql_function::{FirstDocument, JsonField, JsonTablePath};
use sql_types::postgres::builtins::procedure::{
    INT2_FROM_JSONB, INT4_FROM_JSONB, INT8_FROM_JSONB, JSONB_ARRAY_ELEMENT,
    JSONB_ARRAY_ELEMENT_TEXT, JSONB_OBJECT_FIELD, JSONB_OBJECT_FIELD_TEXT, JSONB_PATH_QUERY_FIRST,
    JSONB_PATH_QUERY_FIRST_TZ,
};

pub struct JsonInteger {
    document: usize,
    source: Option<(Source, JsonVariables)>,
    lookup: Lookup,
    target: Oid,
}

enum Lookup {
    Fields(Box<[Step]>),
    Constant(JsonTablePath),
    First { slot: usize, vars: JsonVariables },
}

enum Source {
    Path(ScalarValue),
    Slot(usize),
}

enum Step {
    Field(Box<[u8]>),
    Index(i64),
}

impl Step {
    fn read(input: &PhysicalExpr) -> Option<(&PhysicalExpr, Self)> {
        let PhysicalExprKind::Call {
            function,
            arguments,
            ..
        } = input.kind()
        else {
            return None;
        };
        let [doc, key] = arguments.as_ref() else {
            return None;
        };
        let PhysicalExprKind::Constant(key) = key.kind() else {
            return None;
        };
        let step = match function.oid() {
            JSONB_OBJECT_FIELD_TEXT | JSONB_OBJECT_FIELD => {
                Self::Field(key.as_bytes().ok()??.into())
            }
            JSONB_ARRAY_ELEMENT_TEXT | JSONB_ARRAY_ELEMENT => Self::Index(key.as_i64().ok()??),
            _ => return None,
        };
        Some((doc, step))
    }
}

fn first_call(input: &PhysicalExpr) -> Option<(&PhysicalExpr, &PhysicalExpr, JsonVariables)> {
    let PhysicalExprKind::Call {
        function,
        arguments,
        ..
    } = input.kind()
    else {
        return None;
    };
    if !matches!(
        function.oid(),
        JSONB_PATH_QUERY_FIRST | JSONB_PATH_QUERY_FIRST_TZ
    ) {
        return None;
    }
    let [doc, path, rest @ ..] = arguments.as_ref() else {
        return None;
    };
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
    Some((doc, path, vars))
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
        let (base, lookup) = if let Some((mut base, step)) = Step::read(input) {
            let mut steps = vec![step];
            while let Some((parent, step)) = Step::read(base) {
                steps.push(step);
                base = parent;
            }
            steps.reverse();
            (base, Lookup::Fields(steps.into_boxed_slice()))
        } else {
            let (doc, path, vars) = first_call(input)?;
            let lookup = match path.kind() {
                PhysicalExprKind::Constant(value) => {
                    Lookup::Constant(JsonTablePath::first_integer(value, &vars, target)?)
                }
                _ => Lookup::First {
                    slot: path.input_slot()?.0,
                    vars,
                },
            };
            (doc, lookup)
        };
        // A query_first result can feed the outer lookup without allocating
        // a new SQL value. Only exact, successful selections may do this.
        let (document, source) = match base.input_slot() {
            Some(slot) => (slot.0, None),
            None => {
                let (root, path, vars) = first_call(base)?;
                let source = match path.kind() {
                    PhysicalExprKind::Constant(value) => Source::Path(value.clone()),
                    _ => Source::Slot(path.input_slot()?.0),
                };
                (root.input_slot()?.0, Some((source, vars)))
            }
        };
        Some(JsonInteger {
            document,
            source,
            lookup,
            target,
        })
    }
}

impl JsonInteger {
    pub fn borrow_slots(&self) -> Option<values::JsonFields<usize>> {
        if self.source.is_some() {
            return None;
        }
        Some(values::JsonFields {
            document: self.document,
            path: match self.lookup {
                Lookup::First { slot, .. } => Some(slot),
                _ => None,
            },
        })
    }

    pub fn borrowed(
        &self,
        fields: values::JsonFields<&[u8]>,
        ctx: EvalContext<'_>,
    ) -> Result<Option<ScalarValue>, Error> {
        if let Lookup::First { vars, .. } = &self.lookup {
            let Some(code) = fields.path else {
                return Ok(None);
            };
            return self.convert(vars.first_packed_scalar(fields.document, code, ctx.functions)?);
        }
        let Some(field) = JsonField::read(fields.document) else {
            return Ok(None);
        };
        self.project_field(field, ctx)
    }

    fn project_field(
        &self,
        mut field: JsonField<'_>,
        ctx: EvalContext<'_>,
    ) -> Result<Option<ScalarValue>, Error> {
        match &self.lookup {
            Lookup::Constant(path) => {
                ctx.functions.control.check()?;
                Ok(path.field_column(field, ctx.functions.control.memory_budget_bytes()))
            }
            Lookup::Fields(steps) => {
                for step in steps {
                    let next = match step {
                        Step::Field(key) => field.member(key),
                        Step::Index(index) => field.element(*index),
                    };
                    let Some(child) = next else { return Ok(None) };
                    field = child;
                }
                self.convert(field.scalar())
            }
            Lookup::First { .. } => Ok(None),
        }
    }

    pub fn project<'a>(
        &self,
        get: impl Fn(usize) -> Option<&'a ScalarValue>,
        ctx: EvalContext<'_>,
    ) -> Result<Option<ScalarValue>, Error> {
        let Some(doc) = get(self.document) else {
            return Ok(None);
        };
        let item = if let Some((source, vars)) = &self.source {
            let path = match source {
                Source::Path(path) => path,
                Source::Slot(slot) => {
                    let Some(path) = get(*slot) else {
                        return Ok(None);
                    };
                    path
                }
            };
            match vars.input(doc, path).first_document(ctx.functions)? {
                FirstDocument::Row(row) => Some(row),
                FirstDocument::Empty => return Ok(Some(ScalarValue::NULL)),
                FirstDocument::Evaluate => return Ok(None),
            }
        } else {
            None
        };
        let raw = match &self.lookup {
            Lookup::Fields(_) | Lookup::Constant(_) => {
                return match item {
                    Some(row) => self.project_field(row.field(), ctx),
                    None => match doc.packed_json(Oid::JSONB).and_then(JsonField::read) {
                        Some(field) => self.project_field(field, ctx),
                        None => Ok(None),
                    },
                };
            }
            Lookup::First { slot, vars } => {
                let Some(path) = get(*slot) else {
                    return Ok(None);
                };
                if doc.is_null() || path.is_null() {
                    return Ok(Some(ScalarValue::NULL));
                }
                match item {
                    Some(ref row) => row.input(vars, path)?,
                    None => vars.input(doc, path),
                }
                .first_scalar(ctx.functions)?
            }
        };
        self.convert(raw)
    }

    fn convert(&self, raw: Option<&str>) -> Result<Option<ScalarValue>, Error> {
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
