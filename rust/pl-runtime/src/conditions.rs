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
    pub sqlstate: [u8; 5],
    pub message: Box<[u8]>,
    pub severity: Severity,
    pub internal: bool,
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

#[derive(Clone, Copy, Debug)]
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

pub(crate) fn scalar_condition(error: sql_scalar::Error) -> Option<Condition> {
    use sql_scalar::{Error, SignedOperation};
    let (mysql_errno, sqlstate, message) = match error {
        Error::Overflow { operation, left, right } => {
            let operator = match operation {
                SignedOperation::Add => "+",
                SignedOperation::Sub => "-",
                SignedOperation::Mul => "*",
                SignedOperation::Div => "div",
                SignedOperation::Mod => "mod",
            };
            let message = format!("BIGINT value is out of range in ''({left} {operator} {right})''");
            (1690, *b"22003", message.into_bytes().into_boxed_slice())
        }
        Error::DivisionByZero => (1365, *b"22012", Box::from(&b"Divided by zero"[..])),
        Error::SignedOutOfRange { .. }
        | Error::UnsignedOutOfRange { .. }
        | Error::Decimal(sql_scalar::DecimalError::OutOfRange) => {
            (1264, *b"22003", Box::from(&b"Out of range value for column"[..]))
        }
        _ => return None,
    };
    Some(Condition {
        code: 0,
        mysql_errno,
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
            sqlstate: *b"24000",
            message: Box::from(message),
            severity: Severity::Error,
            internal: false,
        }
    }
}
