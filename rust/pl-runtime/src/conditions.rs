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
    pub resume: Address,
    pub conditions: Box<[Matcher]>,
}

impl Handler {
    pub(crate) fn valid(&self, len: usize) -> bool {
        self.protected.start < self.protected.end
            && self.protected.end <= len
            && self.entry < len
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
