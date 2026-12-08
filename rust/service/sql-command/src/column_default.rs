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

use std::borrow::Cow;

use sql_parser::{
    decode_binary_literal, default_arguments, default_expression, default_literal, default_source,
    BinaryNotation, DefaultArguments, DefaultForm, LiteralKind, Node, Span,
};
use sql_types::BitType;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StoredDefaultError<E> {
    Engine(E),
    UnknownRoutine(usize),
    ColumnReference,
}

pub(crate) trait StoredDefaultBinder {
    type Error;

    fn first_reference_arity(&self) -> Option<usize>;
    fn access_is_routine(&self, slot: usize) -> bool;
    fn formalize(&mut self) -> Result<(), Self::Error>;
}

pub(crate) fn bind_stored_default<B: StoredDefaultBinder>(
    binder: &mut B,
) -> Result<(), StoredDefaultError<B::Error>> {
    if let Some(arity) = binder.first_reference_arity() {
        let routine = (0..arity).find(|&slot| binder.access_is_routine(slot));
        return Err(routine.map_or(StoredDefaultError::ColumnReference, StoredDefaultError::UnknownRoutine));
    }
    binder.formalize().map_err(StoredDefaultError::Engine)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CastTarget {
    Scalar,
    EnumOrSet,
}

#[derive(Clone, Copy)]
pub(crate) enum Evaluation {
    Validate { target: CastTarget },
    Materialize { target: CastTarget },
}

pub(crate) trait DefaultEvaluator {
    type Error;

    fn bind_source(&mut self, convert_schema_text: bool) -> Result<(), Self::Error>;
    fn transform(&mut self) -> Result<(), Self::Error>;
    fn evaluate(&mut self) -> Result<(), Self::Error>;
    fn cast(&mut self, target: CastTarget, validate: bool) -> Result<(), Self::Error>;
    fn validate_assignment(&mut self) -> Result<(), Self::Error>;
    fn source_is_empty_literal(&self) -> bool;
    fn store_expression(&mut self, empty_literal: bool) -> Result<(), Self::Error>;
    fn publish_value(&mut self) -> Result<(), Self::Error>;
}

pub(crate) fn evaluate_stored_default<E: DefaultEvaluator>(
    evaluator: &mut E,
    evaluation: Evaluation,
) -> Result<(), E::Error> {
    let validate = matches!(evaluation, Evaluation::Validate { .. });
    evaluator.bind_source(validate)?;
    if validate {
        evaluator.transform()?;
    }
    evaluator.evaluate()?;
    match evaluation {
        Evaluation::Validate { target } => {
            evaluator.cast(target, true)?;
            evaluator.validate_assignment()?;
            evaluator.store_expression(evaluator.source_is_empty_literal())
        }
        Evaluation::Materialize { target } => {
            evaluator.cast(target, false)?;
            evaluator.publish_value()
        }
    }
}

pub(crate) enum TemporalInput {
    Date,
    Time,
    Timestamp,
}

pub(crate) enum TemporalValue {
    Date(i32),
    MySqlDate(i32),
    Time(i64, i16),
    DateTime(i64, i16),
}

pub(crate) trait LiteralServices {
    fn temporal(&mut self, kind: TemporalInput, text: &[u8]) -> Result<TemporalValue, i32>;
    fn float(&mut self, text: &[u8]) -> Result<f64, i32>;
    fn date_unit(&mut self, name: &[u8], fallback: i64) -> i64;
}

pub(crate) enum Value<'a> {
    Keep,
    Signed(i64),
    Unsigned(u64),
    Boolean(bool),
    Null,
    Float(f64),
    Text(Cow<'a, [u8]>),
    Binary(Cow<'a, [u8]>),
    Decimal(Cow<'a, [u8]>),
    Temporal(TemporalValue),
    CurrentTimestamp(i16, bool),
    Expression,
}

pub(crate) enum Error {
    IllegalType,
    InvalidPoint,
    InvalidSign,
    Unsupported,
    Service(i32),
}

pub(crate) enum Diagnostic {
    ColumnReference,
    Concatenation,
}

pub(crate) struct Failure {
    pub error: Error,
    pub diagnostic: Option<Diagnostic>,
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self {
            error,
            diagnostic: None,
        }
    }
}

pub(crate) struct BoundDefault<'a> {
    pub value: Value<'a>,
    pub expression: Option<Span>,
}

pub(crate) enum DeclaredTimestampDefault {
    Implicit,
    Null,
    Value,
}

pub(crate) struct TimestampDefaultContext {
    pub explicit_defaults: bool,
    pub generated: bool,
    pub first: bool,
    pub declared_nullable: bool,
    pub declared_default: DeclaredTimestampDefault,
    pub on_update: bool,
    pub no_zero_date: bool,
}

pub(crate) enum ImplicitTimestampDefault {
    Keep,
    Required,
    Nullable,
    CurrentTimestamp,
    Zero,
    Null,
    InvalidDefault,
}

pub(crate) fn implicit_timestamp_default(
    context: TimestampDefaultContext,
) -> ImplicitTimestampDefault {
    use DeclaredTimestampDefault as Declared;
    use ImplicitTimestampDefault as Effective;
    if context.explicit_defaults || context.generated {
        return Effective::Keep;
    }
    match (context.declared_nullable, context.declared_default) {
        (true, Declared::Implicit) => Effective::Null,
        (true, Declared::Null | Declared::Value) => Effective::Nullable,
        (false, Declared::Null) => Effective::InvalidDefault,
        (false, Declared::Value) => Effective::Required,
        (false, Declared::Implicit) if context.first && !context.on_update => {
            Effective::CurrentTimestamp
        }
        (false, Declared::Implicit) if context.no_zero_date => Effective::InvalidDefault,
        (false, Declared::Implicit) => Effective::Zero,
    }
}

enum Frame<'a> {
    Negate(bool),
    Arguments(DefaultArguments<'a>, DefaultForm),
}

pub(crate) fn bind<'a>(
    root: &'a Node,
    services: &mut impl LiteralServices,
) -> Result<BoundDefault<'a>, Failure> {
    let mut pending = Vec::new();
    let mut next = root;
    'visit: loop {
        use DefaultForm::*;
        let syntax = default_expression(next);
        let mut value = match syntax.form {
            Hidden => Ok(Value::Keep),
            Literal => bind_literal(syntax.node, services).map_err(Failure::from),
            Timestamp => Ok(Value::CurrentTimestamp(
                syntax.timestamp_precision as i16,
                syntax.literal_timestamp,
            )),
            MinimumInteger => Ok(Value::Signed(i64::MIN)),
            UnsignedDecimal => {
                let digits = default_literal(syntax.node).text;
                Ok(Value::Decimal(Cow::Owned(negative_decimal(digits))))
            }
            Positive => {
                next = syntax.node;
                continue;
            }
            NegateValue | NegateDecimal => {
                pending.push(Frame::Negate(syntax.form == NegateDecimal));
                next = syntax.node;
                continue;
            }
            Expression | QueryMembership | Cast => {
                let mut arguments = default_arguments(syntax.node);
                if let Some(argument) = arguments.next() {
                    pending.push(Frame::Arguments(arguments, syntax.form));
                    next = argument;
                    continue;
                }
                complete_expression(syntax.form, Ok(Value::Keep))
            }
            ColumnReference => Err(Failure {
                error: Error::Unsupported,
                diagnostic: Some(Diagnostic::ColumnReference),
            }),
            Concatenation => Err(Failure {
                error: Error::Unsupported,
                diagnostic: Some(Diagnostic::Concatenation),
            }),
            IllegalType => Err(Error::IllegalType.into()),
            InvalidPoint => Err(Error::InvalidPoint.into()),
        };
        while let Some(frame) = pending.pop() {
            value = match frame {
                Frame::Negate(decimal) => {
                    value.and_then(|value| negate(value, decimal).map_err(Failure::from))
                }
                Frame::Arguments(mut arguments, form) => {
                    if value.is_ok() {
                        if let Some(argument) = arguments.next() {
                            next = argument;
                            pending.push(Frame::Arguments(arguments, form));
                            continue 'visit;
                        }
                    }
                    complete_expression(form, value)
                }
            };
        }
        return value.map(|value| {
            let expression = matches!(value, Value::Expression | Value::CurrentTimestamp(_, false))
                .then(|| default_source(root).span());
            BoundDefault { value, expression }
        });
    }
}

fn complete_expression<'a>(
    form: DefaultForm,
    value: Result<Value<'a>, Failure>,
) -> Result<Value<'a>, Failure> {
    // IN with a query always returns the illegal-type status, even when its subject failed.
    if form == DefaultForm::QueryMembership {
        let diagnostic = value.err().and_then(|failure| failure.diagnostic);
        return Err(Failure {
            error: Error::IllegalType,
            diagnostic,
        });
    }
    value?;
    if form == DefaultForm::Cast {
        Err(Error::IllegalType.into())
    } else {
        Ok(Value::Expression)
    }
}

fn bind_literal<'a>(
    node: &'a Node,
    services: &mut impl LiteralServices,
) -> Result<Value<'a>, Error> {
    use LiteralKind as Kind;
    let literal = default_literal(node);
    let text = match literal.binary_notation {
        BinaryNotation::None => Cow::Borrowed(literal.text),
        notation => Cow::Owned(decode_binary_literal(literal.text, notation)),
    };
    match literal.kind {
        Kind::Integer => {
            let mut integer = literal.integer as i64;
            if !literal.date_unit.is_empty() {
                integer = services.date_unit(literal.date_unit.as_bytes(), integer);
            }
            Ok(Value::Signed(integer))
        }
        Kind::Unsigned => Ok(Value::Unsigned(literal.integer)),
        Kind::String | Kind::NationalString => Ok(Value::Text(text)),
        Kind::Binary => Ok(Value::Binary(text)),
        Kind::Decimal => Ok(Value::Decimal(text)),
        Kind::Boolean => Ok(Value::Boolean(literal.integer != 0)),
        Kind::Null => Ok(Value::Null),
        Kind::Float => services
            .float(&text)
            .map(Value::Float)
            .map_err(Error::Service),
        Kind::Date | Kind::Time | Kind::Timestamp => {
            let kind = match literal.kind {
                Kind::Date => TemporalInput::Date,
                Kind::Time => TemporalInput::Time,
                _ => TemporalInput::Timestamp,
            };
            services
                .temporal(kind, &text)
                .map(Value::Temporal)
                .map_err(Error::Service)
        }
        _ => Err(Error::IllegalType),
    }
}

fn negative_decimal(digits: &[u8]) -> Vec<u8> {
    // Leave room for the sign and the C string terminator in the original
    // decimal formatting limit.
    const MAX_DIGITS: usize = 254;
    let digits = &digits[..digits.len().min(MAX_DIGITS)];
    let mut bytes = Vec::with_capacity(digits.len() + 1);
    bytes.push(b'-');
    bytes.extend_from_slice(digits);
    bytes
}

fn negate(value: Value<'_>, decimal: bool) -> Result<Value<'_>, Error> {
    match value {
        Value::Signed(value) => Ok(Value::Signed(value.wrapping_neg())),
        Value::Float(value) => Ok(Value::Float(-value)),
        Value::Decimal(value) if decimal => {
            Ok(Value::Decimal(Cow::Owned(negative_decimal(&value))))
        }
        _ => Err(Error::InvalidSign),
    }
}

#[cfg(test)]
mod stored_default_tests {
    use super::*;

    struct Binder<'a> {
        references: &'a [&'a [bool]],
        formalized: bool,
    }

    impl StoredDefaultBinder for Binder<'_> {
        type Error = ();

        fn first_reference_arity(&self) -> Option<usize> {
            self.references.first().map(|reference| reference.len())
        }

        fn access_is_routine(&self, slot: usize) -> bool {
            self.references[0][slot]
        }

        fn formalize(&mut self) -> Result<(), ()> {
            self.formalized = true;
            Ok(())
        }
    }

    #[test]
    fn stored_default_chooses_the_first_reference_and_detects_its_first_routine() {
        let mut binder = Binder { references: &[&[false], &[true]], formalized: false };
        assert_eq!(bind_stored_default(&mut binder), Err(StoredDefaultError::ColumnReference));
        assert!(!binder.formalized);
        binder.references = &[&[false, true, true]];
        assert_eq!(bind_stored_default(&mut binder), Err(StoredDefaultError::UnknownRoutine(1)));
        assert!(!binder.formalized);
        binder.references = &[&[]];
        assert_eq!(bind_stored_default(&mut binder), Err(StoredDefaultError::ColumnReference));
        assert!(!binder.formalized);
        binder.references = &[];
        assert_eq!(bind_stored_default(&mut binder), Ok(()));
        assert!(binder.formalized);
    }
}

#[cfg(test)]
mod stored_evaluation_tests {
    use super::*;

    #[derive(Default)]
    struct Evaluator {
        steps: Vec<&'static str>,
        lose_accuracy: bool,
        empty_literal: bool,
    }

    impl DefaultEvaluator for Evaluator {
        type Error = &'static str;

        fn bind_source(&mut self, convert: bool) -> Result<(), Self::Error> {
            self.steps.push(if convert { "convert and bind" } else { "bind" });
            Ok(())
        }

        fn transform(&mut self) -> Result<(), Self::Error> {
            self.steps.push("transform");
            Ok(())
        }

        fn evaluate(&mut self) -> Result<(), Self::Error> {
            self.steps.push("evaluate");
            Ok(())
        }

        fn cast(&mut self, target: CastTarget, validate: bool) -> Result<(), Self::Error> {
            self.steps.push(if validate { "prepare checked cast" } else { "prepare owned cast" });
            self.steps.push(match target {
                CastTarget::Scalar => "cast scalar",
                CastTarget::EnumOrSet => "cast enum or set",
            });
            Ok(())
        }

        fn validate_assignment(&mut self) -> Result<(), Self::Error> {
            self.steps.push("validate assignment");
            if self.lose_accuracy { Err("accuracy lost") } else { Ok(()) }
        }

        fn source_is_empty_literal(&self) -> bool {
            self.empty_literal
        }

        fn store_expression(&mut self, empty_literal: bool) -> Result<(), Self::Error> {
            self.steps.push(if empty_literal { "store empty literal" } else { "store expression" });
            Ok(())
        }

        fn publish_value(&mut self) -> Result<(), Self::Error> {
            self.steps.push("publish value");
            Ok(())
        }
    }

    #[test]
    fn validation_checks_assignment_before_storing_and_preserves_empty_text() {
        let mut eval = Evaluator { empty_literal: true, ..Default::default() };
        let validation = Evaluation::Validate { target: CastTarget::Scalar };
        assert_eq!(evaluate_stored_default(&mut eval, validation), Ok(()));
        assert_eq!(std::mem::take(&mut eval.steps), [
            "convert and bind", "transform", "evaluate", "prepare checked cast", "cast scalar", "validate assignment", "store empty literal",
        ]);

        eval.lose_accuracy = true;
        assert_eq!(evaluate_stored_default(&mut eval, validation), Err("accuracy lost"));
        assert_eq!(eval.steps, [
            "convert and bind", "transform", "evaluate", "prepare checked cast", "cast scalar", "validate assignment",
        ]);
    }

    #[test]
    fn materialization_uses_native_enum_assignment_and_publishes_value() {
        let mut eval = Evaluator { lose_accuracy: true, ..Default::default() };
        assert_eq!(evaluate_stored_default(&mut eval, Evaluation::Materialize { target: CastTarget::EnumOrSet }), Ok(()));
        assert_eq!(eval.steps, ["bind", "evaluate", "prepare owned cast", "cast enum or set", "publish value"]);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LiteralTarget {
    EnumOrSet,
    DateTime,
    MySqlDateTime,
    Time,
    DecimalInt,
    Number,
    SizedReal,
    Other,
}

#[derive(Clone, Copy)]
pub(crate) struct LiteralFacts {
    pub target: LiteralTarget,
    pub null: bool,
    pub same_type: bool,
    pub string_collation_mismatch: bool,
    pub current_timestamp: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LiteralConversion {
    Skip,
    EnumOrSet,
    KeepCurrentTimestamp,
    RejectCurrentTimestamp,
    DecimalInt,
    Number,
    CheckRealAccuracy,
    Scalar,
}

pub(crate) fn literal_conversion(facts: LiteralFacts) -> LiteralConversion {
    if facts.null || (facts.same_type && !facts.string_collation_mismatch) {
        return LiteralConversion::Skip;
    }
    if facts.target == LiteralTarget::EnumOrSet {
        return LiteralConversion::EnumOrSet;
    }
    if facts.current_timestamp {
        return match facts.target {
            LiteralTarget::DateTime | LiteralTarget::MySqlDateTime => LiteralConversion::KeepCurrentTimestamp,
            _ => LiteralConversion::RejectCurrentTimestamp,
        };
    }
    match facts.target {
        LiteralTarget::DecimalInt => LiteralConversion::DecimalInt,
        LiteralTarget::Number => LiteralConversion::Number,
        LiteralTarget::SizedReal => LiteralConversion::CheckRealAccuracy,
        _ => LiteralConversion::Scalar,
    }
}

pub(crate) fn rounds_temporal_literal(same_type: bool, target: LiteralTarget) -> bool {
    same_type && matches!(target, LiteralTarget::Time | LiteralTarget::DateTime)
}

pub(crate) fn bit_default_fits(value: u64, precision: i32) -> bool {
    if precision <= 0 {
        return false;
    }
    let width = precision.min(i32::from(BitType::MAX_WIDTH)) as u64;
    BitType::declare(width).is_some_and(|ty| value <= ty.max_value())
}

pub(crate) fn trim_char_padding<'a>(mut value: &'a [u8], padding: &[u8]) -> &'a [u8] {
    if !padding.is_empty() {
        while let Some(prefix) = value.strip_suffix(padding) {
            value = prefix;
        }
    }
    value
}

pub(crate) fn text_default_fits(character_count: i64, declared_length: i64) -> bool {
    character_count <= declared_length
}

#[cfg(test)]
mod literal_assignment_tests {
    use super::*;

    #[test]
    fn enum_cast_takes_precedence_over_timestamp_and_null_never_casts() {
        let mut facts = LiteralFacts {
            target: LiteralTarget::EnumOrSet,
            null: false,
            same_type: false,
            string_collation_mismatch: false,
            current_timestamp: true,
        };
        assert_eq!(literal_conversion(facts), LiteralConversion::EnumOrSet);
        facts.null = true;
        assert_eq!(literal_conversion(facts), LiteralConversion::Skip);
        facts.null = false;
        facts.target = LiteralTarget::MySqlDateTime;
        assert_eq!(literal_conversion(facts), LiteralConversion::KeepCurrentTimestamp);
        assert!(!rounds_temporal_literal(true, LiteralTarget::MySqlDateTime));
        assert!(rounds_temporal_literal(true, LiteralTarget::DateTime));
        assert!(rounds_temporal_literal(true, LiteralTarget::Time));
        assert!(!rounds_temporal_literal(false, LiteralTarget::Time));
        facts.target = LiteralTarget::Number;
        assert_eq!(literal_conversion(facts), LiteralConversion::RejectCurrentTimestamp);
        facts.current_timestamp = false;
        assert_eq!(literal_conversion(facts), LiteralConversion::Number);
        facts.target = LiteralTarget::DecimalInt;
        assert_eq!(literal_conversion(facts), LiteralConversion::DecimalInt);
        facts.target = LiteralTarget::SizedReal;
        assert_eq!(literal_conversion(facts), LiteralConversion::CheckRealAccuracy);
        facts.target = LiteralTarget::Other;
        facts.same_type = true;
        facts.string_collation_mismatch = true;
        assert_eq!(literal_conversion(facts), LiteralConversion::Scalar);
    }

    #[test]
    fn trimming_uses_the_complete_character_and_only_removes_a_suffix() {
        assert_eq!(trim_char_padding(b"a  ", b" "), b"a");
        assert_eq!(trim_char_padding(b"A\0 \0 \0 ", b" \0"), b"A\0 \0 \0 ");
        assert_eq!(trim_char_padding(b"A\0 \0 \0", b" \0"), b"A\0");
        assert_eq!(trim_char_padding(b"a b ", b" "), b"a b");
        assert_eq!(trim_char_padding(b"a ", b""), b"a ");
    }

    #[test]
    fn bit_default_uses_one_digit_for_zero_and_checks_the_full_unsigned_range() {
        assert!(!bit_default_fits(0, -1));
        assert!(!bit_default_fits(0, 0));
        assert!(bit_default_fits(0, 1));
        assert!(bit_default_fits(7, 3));
        assert!(!bit_default_fits(8, 3));
        assert!(!bit_default_fits(u64::MAX, 63));
        assert!(bit_default_fits(u64::MAX, 64));
        assert!(bit_default_fits(u64::MAX, 65));
    }
}
