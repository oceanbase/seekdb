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

#[derive(Debug)]
pub struct TaskCancellation(Box<[u8]>);

#[derive(Debug)]
pub struct EmptyTaskId;

#[derive(Debug, PartialEq, Eq)]
pub enum TaskIdError {
    TooLong,
    Invalid,
}

/// A trace identifier with validated textual fields. The task service decodes
/// the address header using its native trace representation.
pub struct TaskIdentifier<'a>(&'a [u8]);

impl TaskIdentifier<'_> {
    pub fn as_bytes(&self) -> &[u8] {
        self.0
    }
}

pub trait TaskCancellationService {
    type Error;

    /// Report whether cancellation was accepted. The task owns its background
    /// work and publishes its terminal result independently.
    fn cancel_task(&mut self, id: TaskIdentifier<'_>) -> Result<(), Self::Error>;
}

impl TaskCancellation {
    pub fn new(id: &[u8]) -> Result<Self, EmptyTaskId> {
        if id.is_empty() {
            Err(EmptyTaskId)
        } else {
            Ok(Self(id.into()))
        }
    }

    pub(crate) fn identifier(
        &self,
        buffer_capacity: usize,
    ) -> Result<TaskIdentifier<'_>, TaskIdError> {
        let id = self.0.as_ref();
        // The existing protocol reports overflow only if the NUL-terminated
        // argument would overflow the trace buffer before syntax validation.
        let visible_len = id.iter().position(|byte| *byte == 0).unwrap_or(id.len());
        if visible_len >= buffer_capacity {
            return Err(TaskIdError::TooLong);
        }
        let mut fields = id.split(|byte| *byte == b'-');
        let header = fields.next().ok_or(TaskIdError::Invalid)?;
        let family = header.first().ok_or(TaskIdError::Invalid)?;
        let address_header = variable_hex(&header[1..]).ok_or(TaskIdError::Invalid)?;
        match family {
            b'Y' => (),
            b'Z' if u32::try_from(address_header).is_ok() => (),
            _ => return Err(TaskIdError::Invalid),
        }
        let sequence = fields.next().ok_or(TaskIdError::Invalid)?;
        if sequence.len() != 16
            || hex(sequence).is_none()
            || fields.next().and_then(variable_hex).is_none()
            || fields.next().and_then(variable_hex).is_none()
            || fields.next().is_some()
        {
            return Err(TaskIdError::Invalid);
        }
        Ok(TaskIdentifier(id))
    }
}

fn variable_hex(value: &[u8]) -> Option<u64> {
    if value.len() > 1 && value.first() == Some(&b'0') {
        None
    } else {
        hex(value)
    }
}

fn hex(value: &[u8]) -> Option<u64> {
    if value.iter().all(u8::is_ascii_hexdigit) {
        u64::from_str_radix(std::str::from_utf8(value).ok()?, 16).ok()
    } else {
        None
    }
}
