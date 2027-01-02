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
    JSONB_ARRAY_ELEMENT_TEXT, JSONB_BUILD_ARRAY_ANY, JSONB_BUILD_OBJECT_ANY, JSONB_OBJECT_FIELD,
    JSONB_OBJECT_FIELD_TEXT, JSONB_PATH_QUERY_FIRST, JSONB_PATH_QUERY_FIRST_TZ,
};

pub struct JsonInteger {
    document: Document,
    source: Option<(Source, JsonVariables)>,
    lookup: Lookup,
    target: Oid,
}

enum Document {
    Slot(usize),
    Scalars(Box<[Argument]>),
}

struct Argument {
    source: Source,
    ty: Oid,
}

impl Document {
    // Only constants and input slots are safe to inspect here. In particular,
    // never skip a volatile expression, a domain check or session conversion.
    fn constructor(expr: &PhysicalExpr, lookup: &Lookup) -> Option<Document> {
        let PhysicalExprKind::Call {
            function,
            arguments,
            ..
        } = expr.kind()
        else {
            return None;
        };
        let Lookup::Fields(steps) = lookup else {
            return None;
        };
        let object = match (function.oid(), steps.as_ref()) {
            (JSONB_BUILD_OBJECT_ANY, [Step::Field(_)]) if arguments.len().is_multiple_of(2) => true,
            (JSONB_BUILD_ARRAY_ANY, [Step::Index(_)]) => false,
            _ => return None,
        };
        let mut inputs = Vec::with_capacity(arguments.len());
        for (i, arg) in arguments.iter().enumerate() {
            let source = match arg.kind() {
                PhysicalExprKind::Constant(v) => Source::Constant(v.clone()),
                _ => Source::Slot(arg.input_slot()?.0),
            };
            let ty = arg.result_type().oid();
            match ty {
                Oid::TEXT | Oid::VARCHAR | Oid::UNKNOWN => {}
                Oid::INVALID if matches!(&source, Source::Constant(v) if v.is_null()) => {}
                Oid::BOOL | Oid::INT2 | Oid::INT4 | Oid::INT8 if !object || i % 2 == 1 => {}
                _ => return None,
            }
            inputs.push(Argument { source, ty });
        }
        Some(Document::Scalars(inputs.into_boxed_slice()))
    }
}

enum Lookup {
    Fields(Box<[Step]>),
    Constant(JsonTablePath),
    First { slot: usize, vars: JsonVariables },
}

enum Source {
    Constant(ScalarValue),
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
            Some(slot) => (Document::Slot(slot.0), None),
            None => {
                if let Some(document) = Document::constructor(base, &lookup) {
                    return Some(JsonInteger {
                        document,
                        source: None,
                        lookup,
                        target,
                    });
                }
                let (root, path, vars) = first_call(base)?;
                let source = match path.kind() {
                    PhysicalExprKind::Constant(value) => Source::Constant(value.clone()),
                    _ => Source::Slot(path.input_slot()?.0),
                };
                (Document::Slot(root.input_slot()?.0), Some((source, vars)))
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
        let path = match (&self.source, &self.lookup) {
            (Some((Source::Slot(inner), _)), Lookup::First { slot, .. }) if inner != slot => {
                return None;
            }
            (Some((Source::Slot(inner), _)), _) => Some(*inner),
            (_, Lookup::First { slot, .. }) => Some(*slot),
            _ => None,
        };
        let Document::Slot(document) = self.document else {
            return None;
        };
        Some(values::JsonFields { document, path })
    }

    pub fn borrowed(
        &self,
        fields: values::JsonFields<&[u8]>,
        ctx: EvalContext<'_>,
    ) -> Result<Option<ScalarValue>, Error> {
        self.project_bytes(fields.document, |_| fields.path, ctx)
    }

    fn project_bytes<'a>(
        &self,
        data: &[u8],
        path: impl Fn(usize) -> Option<&'a [u8]>,
        ctx: EvalContext<'_>,
    ) -> Result<Option<ScalarValue>, Error> {
        let item = if let Some((source, vars)) = &self.source {
            let code = match source {
                Source::Constant(value) => value.packed_json(Oid::JSONPATH),
                Source::Slot(slot) => path(*slot),
            };
            let Some(code) = code else { return Ok(None) };
            match vars.first_packed_document(data, code, ctx.functions)? {
                FirstDocument::Row(field) => Some(field),
                FirstDocument::Empty => return Ok(Some(ScalarValue::NULL)),
                FirstDocument::Evaluate => return Ok(None),
            }
        } else {
            None
        };
        if let Lookup::First { slot, vars } = &self.lookup {
            let Some(code) = path(*slot) else {
                return Ok(None);
            };
            return self.convert(vars.first_packed_scalar(data, item, code, ctx.functions)?);
        }
        match item.or_else(|| JsonField::read(data)) {
            Some(field) => self.project_field(field, ctx),
            None => Ok(None),
        }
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
        let slot = match &self.document {
            Document::Slot(slot) => *slot,
            Document::Scalars(inputs) => return Ok(self.select_scalar(inputs, get)),
        };
        let Some(doc) = get(slot) else {
            return Ok(None);
        };
        if doc.is_null() {
            return Ok(Some(ScalarValue::NULL));
        }
        let Some(data) = doc.packed_json(Oid::JSONB) else {
            return Ok(None);
        };
        self.project_bytes(data, |slot| get(slot)?.packed_json(Oid::JSONPATH), ctx)
    }

    // A constructor followed by one lookup need not emit a binary image.
    // Validate every field, including shadowed ones. A miss in this fast
    // path returns control to the normal evaluator for SQL diagnostics.
    fn select_scalar<'a>(
        &self,
        inputs: &[Argument],
        get: impl Fn(usize) -> Option<&'a ScalarValue>,
    ) -> Option<ScalarValue> {
        let Lookup::Fields(steps) = &self.lookup else {
            return None;
        };
        let mut selected = match steps.as_ref() {
            [Step::Index(i)] if *i < 0 => inputs.len().checked_sub(i.unsigned_abs() as usize),
            [Step::Index(i)] => Some(*i as usize),
            _ => None,
        };
        let mut result = Some(ScalarValue::NULL);
        for (index, arg) in inputs.iter().enumerate() {
            let value = match &arg.source {
                Source::Constant(value) => value,
                Source::Slot(slot) => get(*slot)?,
            };
            let text =
                if !value.is_null() && matches!(arg.ty, Oid::TEXT | Oid::VARCHAR | Oid::UNKNOWN) {
                    let bytes = value.as_bytes().ok()??;
                    charset::decode_utf8(bytes).ok()?;
                    if bytes.contains(&0) {
                        return None;
                    }
                    Some(bytes)
                } else {
                    None
                };
            if let [Step::Field(key)] = steps.as_ref() {
                if index.is_multiple_of(2) {
                    if text? == key.as_ref() {
                        selected = Some(index + 1);
                    }
                    continue;
                }
            }
            if selected != Some(index) {
                continue;
            }
            result = if value.is_null() {
                Some(ScalarValue::NULL)
            } else if matches!(arg.ty, Oid::INT2 | Oid::INT4 | Oid::INT8) {
                let n = value.as_i64().ok()??;
                match self.target {
                    Oid::INT2 => i16::try_from(n).ok().map(ScalarValue::smallint),
                    Oid::INT4 => i32::try_from(n).ok().map(ScalarValue::integer),
                    Oid::INT8 => Some(ScalarValue::bigint(n)),
                    _ => None,
                }
            } else {
                None
            };
        }
        result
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
