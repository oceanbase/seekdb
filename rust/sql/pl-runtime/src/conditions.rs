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

use crate::Address;
use scalar::{PhysicalExpr, Value};
use std::sync::Arc;
use std::ops::Range;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Severity {
    Error,
    Warning,
    Note,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Condition {
    pub code: i32,
    pub mysql_errno: u32,
    pub diagnostic_code: Option<i32>,
    pub sqlstate: [u8; 5],
    pub message: Box<[u8]>,
    pub severity: Severity,
    pub internal: bool,
}

pub(crate) fn case_not_found() -> Condition {
    Condition {
        code: 0,
        mysql_errno: 1339,
        diagnostic_code: None,
        sqlstate: *b"20000",
        message: Box::from(&b"Case not found for CASE statement"[..]),
        severity: Severity::Error,
        internal: false,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Signal {
    pub sqlstate: [u8; 5],
    pub mysql_errno: Option<u16>,
    pub message: Option<Box<[u8]>>,
}

impl Signal {
    pub(crate) fn condition(&self) -> Condition {
        let class = &self.sqlstate[..2];
        let warning = class == b"01";
        let not_found = class == b"02";
        let default_message: &[u8] = if not_found {
            b"Unhandled user-defined not found condition"
        } else {
            b"Unhandled user-defined exception condition"
        };
        Condition {
            code: 0,
            mysql_errno: u32::from(self.mysql_errno.unwrap_or_else(|| default_signal_errno(class))),
            diagnostic_code: None,
            sqlstate: if warning && self.mysql_errno.is_none() {
                *b"01000"
            } else {
                self.sqlstate
            },
            message: self
                .message
                .clone()
                .unwrap_or_else(|| Box::from(default_message)),
            severity: if warning {
                Severity::Warning
            } else {
                Severity::Error
            },
            internal: false,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Resignal {
    pub sqlstate: Option<[u8; 5]>,
    pub mysql_errno: Option<u16>,
    pub message: Option<Box<[u8]>>,
}

impl Resignal {
    pub(crate) fn condition(&self, caught: &Condition) -> Condition {
        let sqlstate = self.sqlstate.unwrap_or(caught.sqlstate);
        let class = &sqlstate[..2];
        let warning = class == b"01" && (self.sqlstate.is_some() || caught.severity != Severity::Error);
        let mysql_errno = self.mysql_errno.map(u32::from).unwrap_or_else(|| {
            if warning || self.sqlstate.is_some() {
                u32::from(default_signal_errno(class))
            } else {
                caught.mysql_errno
            }
        });
        Condition {
            code: caught.code,
            mysql_errno,
            diagnostic_code: None,
            sqlstate: if warning {
                if self.mysql_errno.is_some() {
                    self.sqlstate.unwrap_or(*b"HY000")
                } else {
                    *b"01000"
                }
            } else {
                sqlstate
            },
            message: self.message.clone().unwrap_or_else(|| caught.message.clone()),
            severity: if warning { Severity::Warning } else { Severity::Error },
            internal: caught.internal && self.sqlstate.is_none() && self.mysql_errno.is_none(),
        }
    }
}

fn default_signal_errno(class: &[u8]) -> u16 {
    match class {
        b"01" => 1642,
        b"02" => 1643,
        _ => 1644,
    }
}

#[derive(Clone, Debug)]
pub struct SignalOperands {
    pub target: SignalTarget,
    pub mysql_errno: Option<Arc<PhysicalExpr>>,
    pub message: Option<Arc<PhysicalExpr>>,
    pub invalid_item_code: i32,
}

#[derive(Clone, Copy, Debug)]
pub enum SignalTarget {
    Signal([u8; 5]),
    Resignal(Option<[u8; 5]>),
}

impl SignalOperands {
    pub(crate) fn condition(
        &self,
        caught: Option<&Condition>,
        eval: impl Fn(&Arc<PhysicalExpr>) -> Result<Value, scalar::Error>,
    ) -> Result<Condition, crate::Fault> {
        use crate::Fault;

        let mysql_errno = if let Some(expression) = &self.mysql_errno {
            match eval(expression).map_err(Fault::Scalar)? {
                Value::Signed(value) if (1..=i64::from(u16::MAX)).contains(&value) => {
                    Some(value as u16)
                }
                Value::Signed(value) => {
                    return Err(self.invalid_item("MYSQL_ERRNO", &value.to_string()))
                }
                Value::Null => return Err(self.invalid_item("MYSQL_ERRNO", "NULL")),
                _ => return Err(Fault::InvalidProgram),
            }
        } else {
            None
        };
        let message = if let Some(expression) = &self.message {
            match eval(expression).map_err(Fault::Scalar)? {
                Value::Text(bytes, _) | Value::Binary(bytes) => {
                    let limit = match self.target {
                        SignalTarget::Signal(state) if &state[..2] != b"01" => 128,
                        _ => 127,
                    };
                    let bytes = &bytes[..bytes.len().min(limit)];
                    Some(Box::from(
                        bytes.split(|&byte| byte == 0).next().unwrap_or_default(),
                    ))
                }
                Value::Null => return Err(self.invalid_item("MESSAGE_TEXT", "NULL")),
                _ => return Err(Fault::InvalidProgram),
            }
        } else {
            None
        };
        Ok(match self.target {
            SignalTarget::Signal(sqlstate) => Signal {
                sqlstate,
                mysql_errno,
                message,
            }
            .condition(),
            SignalTarget::Resignal(sqlstate) => {
                let caught = caught.ok_or(Fault::InvalidProgram)?;
                Resignal {
                    sqlstate,
                    mysql_errno,
                    message,
                }
                .condition(caught)
            }
        })
    }

    fn invalid_item(&self, item: &str, value: &str) -> crate::Fault {
        crate::Fault::Signal(Condition {
            code: self.invalid_item_code,
            mysql_errno: 1231,
            diagnostic_code: None,
            sqlstate: *b"42000",
            message: format!("Variable '{item}' can't be set to the value of '{value}'")
                .into_bytes()
                .into_boxed_slice(),
            severity: Severity::Error,
            internal: false,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Matcher {
    ErrorNumber(u32),
    SqlState([u8; 5]),
    Exception,
    Warning,
    NotFound,
    Others,
}

impl Matcher {
    fn precedence(self, condition: &Condition) -> Option<u8> {
        let class = &condition.sqlstate[..2];
        match self {
            Self::ErrorNumber(code) if code == condition.mysql_errno => Some(0),
            Self::SqlState(state) if state == condition.sqlstate => Some(1),
            Self::Exception
                if condition.severity == Severity::Error
                    && !condition.internal
                    && !matches!(class, b"00" | b"01" | b"02" | [0, 0]) =>
            {
                Some(2)
            }
            Self::Warning if class == b"01" || condition.severity == Severity::Warning => Some(3),
            Self::NotFound if class == b"02" => Some(4),
            Self::Others if !condition.internal => Some(5),
            _ => None,
        }
    }
}

/// The binder supplies the statement range, the lexical declaration depth,
/// the handler's body address and the instruction to resume after its body.
#[derive(Debug)]
pub struct Handler {
    pub protected: Range<Address>,
    pub depth: usize,
    pub entry: Address,
    pub body_end: Address,
    pub resume: Address,
    pub conditions: Box<[Matcher]>,
}

impl Handler {
    pub(crate) fn valid(&self, len: usize) -> bool {
        self.protected.start < self.protected.end
            && self.protected.end <= len
            && self.entry < len
            && self.entry < self.body_end
            && self.body_end <= len
            && !self.protected.contains(&self.entry)
            && self.resume <= len
            && !self.conditions.is_empty()
    }

    pub(crate) fn rank(&self, statement: Address, condition: &Condition) -> Option<(usize, u8)> {
        if !self.protected.contains(&statement) {
            return None;
        }
        self.conditions
            .iter()
            .filter_map(|matcher| matcher.precedence(condition))
            .min()
            .map(|specificity| (self.depth, u8::MAX - specificity))
    }
}

fn scientific_operand(value: f64) -> String {
    let text = format!("{value:.6e}");
    let Some((mantissa, exponent)) = text.split_once('e') else {
        return text;
    };
    let exponent: i16 = exponent.parse().expect("f64 exponent fits in i16");
    let sign = if exponent < 0 { '-' } else { '+' };
    format!("{mantissa}e{sign}{:02}", exponent.unsigned_abs())
}

pub(crate) fn scalar_overflow(error: scalar::Error) -> Option<(&'static str, String)> {
    use scalar::Error;
    let (ty, operands) = match error {
        Error::Overflow { operation, left, right } => {
            let operator = operation.sql_operator();
            ("BIGINT", format!("{left} {operator} {right}"))
        }
        Error::UnsignedOverflow { operation, left, right } => {
            let operator = operation.sql_operator();
            ("BIGINT UNSIGNED", format!("{left} {operator} {right}"))
        }
        Error::SignedSubtractOverflow { left, right } => ("BIGINT", format!("{left} - {right}")),
        Error::MixedIntegerOverflow { operation, signed, unsigned, signed_left } => {
            let operator = operation.sql_operator();
            let expression = if signed_left {
                format!("{signed} {operator} {unsigned}")
            } else {
                format!("{unsigned} {operator} {signed}")
            };
            ("BIGINT UNSIGNED", expression)
        }
        Error::FloatingOverflow { operation, single_precision, left_bits, right_bits } => {
            let ty = match (single_precision, operation) {
                (false, _) => "DOUBLE",
                (true, scalar::FloatingOperation::Div) => "BINARY_FLOAT",
                (true, _) => "FLOAT",
            };
            let left = scientific_operand(f64::from_bits(left_bits));
            let right = scientific_operand(f64::from_bits(right_bits));
            (ty, format!("{left} {} {right}", operation.sql_operator()))
        }
        _ => return None,
    };
    Some((ty, format!("'({operands})'")))
}

pub(crate) fn scalar_condition(error: scalar::Error) -> Option<Condition> {
    use scalar::Error;
    let (mysql_errno, sqlstate, message) = match error {
        Error::Overflow { .. }
        | Error::UnsignedOverflow { .. }
        | Error::SignedSubtractOverflow { .. }
        | Error::MixedIntegerOverflow { .. }
        | Error::FloatingOverflow { .. } => {
            let (ty, expression) = scalar_overflow(error)?;
            let message = format!("{ty} value is out of range in '{expression}'");
            (1690, *b"22003", message.into_bytes().into_boxed_slice())
        }
        Error::DivisionByZero => (1365, *b"22012", Box::from(&b"Divided by zero"[..])),
        Error::InvalidTemporal => (1292, *b"22007", Box::from(&b"Incorrect value"[..])),
        Error::UnexpectedTimeZoneTransition => {
            // The server exposes 5297 in diagnostics without a MySQL handler number.
            return Some(Condition {
                code: 0,
                mysql_errno: 0,
                diagnostic_code: Some(5297),
                sqlstate: *b"HY000",
                message: Box::from(&b"unexpected time zone info transition"[..]),
                severity: Severity::Error,
                internal: false,
            });
        }
        Error::StringTooLong => (4019, *b"HY000", Box::from(&b"Size overflow"[..])),
        Error::ValueTooLong => (1406, *b"22001", Box::from(&b"Data too long for column"[..])),
        Error::DataTruncated => (1265, *b"01000", Box::from(&b"Data truncated for argument"[..])),
        Error::NegationOverflow | Error::BitDivisionOutOfRange => {
            (1690, *b"22003", Box::from(&b"value is out of range"[..]))
        }
        Error::Decimal(scalar::DecimalError::FloatingSourceOutOfRange) => (
            1264,
            *b"22003",
            Box::from(&b"Result value was out of range when casting varchar to number"[..]),
        ),
        Error::SignedOutOfRange { .. }
        | Error::UnsignedOutOfRange { .. }
        | Error::IntegerDomainOutOfRange
        | Error::FloatOutOfRange
        | Error::Decimal(scalar::DecimalError::OutOfRange) => {
            (1264, *b"22003", Box::from(&b"Out of range value for column"[..]))
        }
        _ => return None,
    };
    Some(Condition {
        code: 0,
        mysql_errno,
        diagnostic_code: None,
        sqlstate,
        message,
        severity: Severity::Error,
        internal: false,
    })
}

impl crate::CursorError {
    pub(crate) fn condition(self) -> Condition {
        let (mysql_errno, message): (u32, &[u8]) = match self {
            Self::AlreadyOpen => (1325, b"Cursor is already open"),
            Self::NotOpen => (1326, b"Cursor is not open"),
        };
        Condition {
            code: 0,
            mysql_errno,
            diagnostic_code: None,
            sqlstate: *b"24000",
            message: Box::from(message),
            severity: Severity::Error,
            internal: false,
        }
    }
}
