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

use sql_parser::{FreezeTarget, Node, RoleTransition, TracepointOption};
use std::num::NonZeroU64;

#[derive(Debug)]
pub enum StorageCommand {
    MinorFreeze(Option<NonZeroU64>),
    MajorFreeze,
    TabletMajorFreeze(NonZeroU64),
    TransitionRole {
        transition: RoleTransition,
        verify: bool,
    },
    SetTracepoint(Tracepoint),
}

#[derive(Debug)]
pub struct Tracepoint {
    pub number: i64,
    pub name: Box<[u8]>,
    pub occurrence: i64,
    pub frequency: i64,
    pub error: i64,
    pub condition: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum BindError {
    InvalidTablet,
    MixedTracepointSelectors,
    InvalidTracepointNumber,
}

#[derive(Debug, PartialEq, Eq)]
pub enum StorageOutcome {
    Done,
    MajorFreezePending,
}

pub trait StorageService {
    type Error;

    fn minor_freeze(&mut self, tablet: Option<NonZeroU64>) -> Result<(), Self::Error>;
    fn major_freeze(&mut self) -> Result<StorageOutcome, Self::Error>;
    fn tablet_major_freeze(&mut self, tablet: NonZeroU64) -> Result<(), Self::Error>;
    fn transition_role(
        &mut self,
        transition: RoleTransition,
        verify: bool,
    ) -> Result<(), Self::Error>;
    fn set_tracepoint(&mut self, tracepoint: &Tracepoint) -> Result<(), Self::Error>;
}

impl StorageCommand {
    pub fn bind(statement: &Node) -> Result<Option<Self>, BindError> {
        if let Some(freeze) = statement.freeze() {
            let tablet = match freeze.target {
                FreezeTarget::All => None,
                FreezeTarget::Tablet(id) => NonZeroU64::new(id),
                FreezeTarget::Invalid => return Err(BindError::InvalidTablet),
            };
            let command = match (freeze.major, tablet) {
                (false, tablet) => Self::MinorFreeze(tablet),
                (true, Some(tablet)) => Self::TabletMajorFreeze(tablet),
                (true, None) => Self::MajorFreeze,
            };
            return Ok(Some(command));
        }
        if let Some(transition) = statement.role_transition() {
            return Ok(Some(Self::TransitionRole {
                transition: transition.operation,
                verify: transition.verify,
            }));
        }
        statement
            .tracepoint()
            .map(|options| Tracepoint::bind(options).map(Self::SetTracepoint))
            .transpose()
    }

    pub fn execute<S: StorageService>(&self, service: &mut S) -> Result<StorageOutcome, S::Error> {
        match self {
            Self::MinorFreeze(tablet) => service.minor_freeze(*tablet),
            Self::MajorFreeze => return service.major_freeze(),
            Self::TabletMajorFreeze(tablet) => service.tablet_major_freeze(*tablet),
            Self::TransitionRole { transition, verify } => {
                service.transition_role(*transition, *verify)
            }
            Self::SetTracepoint(request) => service.set_tracepoint(request),
        }
        .map(|()| StorageOutcome::Done)
    }
}

impl Tracepoint {
    fn bind<'a>(options: impl Iterator<Item = TracepointOption<'a>>) -> Result<Self, BindError> {
        let mut request = Self {
            number: 0,
            name: Box::default(),
            occurrence: 0,
            frequency: 1,
            error: 0,
            condition: 0,
        };
        for option in options {
            match option {
                TracepointOption::Name(_) if request.number != 0 => {
                    return Err(BindError::MixedTracepointSelectors);
                }
                TracepointOption::Number(_) if !request.name.is_empty() => {
                    return Err(BindError::MixedTracepointSelectors);
                }
                TracepointOption::Name(name) => request.name = name.into(),
                TracepointOption::Number(number) => request.number = number,
                TracepointOption::Occurrence(value) if value > 0 => request.occurrence = value,
                TracepointOption::Frequency(Some(value)) if value >= 0 => request.frequency = value,
                TracepointOption::Frequency(None) => {}
                TracepointOption::Occurrence(_) | TracepointOption::Frequency(Some(_)) => {
                    return Err(BindError::InvalidTracepointNumber);
                }
                TracepointOption::Error(code) => {
                    request.error = if code > 0 { -code } else { code }
                }
                TracepointOption::Condition(condition) => request.condition = condition,
            }
        }
        Ok(request)
    }
}
