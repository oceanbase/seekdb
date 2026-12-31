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

//! Structural comparison on borrowed jsonb containers.
use super::{
    jsonb::{self, Node},
    Error,
};

pub(super) fn normalized(raw: &str) -> &str {
    if raw.contains('.') {
        raw.trim_end_matches('0').trim_end_matches('.')
    } else {
        raw
    }
}

pub fn equal(left: &str, right: &str) -> Result<bool, Error> {
    if left == right {
        return Ok(true);
    }
    compare(
        Node::root(&jsonb::encode(left)?)?,
        Node::root(&jsonb::encode(right)?)?,
        true,
    )
}

pub fn contains(left: Node<'_>, right: Node<'_>) -> Result<bool, Error> {
    // Only the outermost array can directly contain a scalar query.
    if let ("array", Some(raw)) = (left.kind(), right.scalar()?) {
        for i in 0..left.count() {
            if left.child(i)?.scalar()?.map(normalized) == Some(normalized(raw)) {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    compare(left, right, false)
}

struct Frame<'a> {
    left: Node<'a>,
    right: Node<'a>,
    required: usize,
    candidate: usize,
}

impl<'a> Frame<'a> {
    fn new(left: Node<'a>, right: Node<'a>) -> Self {
        Self {
            left,
            right,
            required: 0,
            candidate: 0,
        }
    }
}

// Resume the parent after each child. For containment each array element
// on the right may match any element on the left, including a previous hit.
fn compare<'a>(left: Node<'a>, right: Node<'a>, exact: bool) -> Result<bool, Error> {
    let mut frames = vec![Frame::new(left, right)];
    let mut result = None;
    while let Some(frame) = frames.last_mut() {
        let Frame {
            left,
            right,
            required,
            candidate,
        } = frame;
        let search = !exact && left.kind() == "array";
        match result.take() {
            Some(true) => {
                *required += 1;
                *candidate = 0;
            }
            Some(false) if search => *candidate += 1,
            Some(false) => {
                frames.pop();
                result = Some(false);
                continue;
            }
            None => {}
        }
        let matched = if left.kind() != right.kind() || exact && left.count() != right.count() {
            false
        } else if let Some(raw) = right.scalar()? {
            left.scalar()?.map(normalized) == Some(normalized(raw))
        } else if *required == right.count() {
            true
        } else {
            let next = if left.kind() == "object" {
                left.at(right.key(*required)?)?
            } else if *candidate < left.count() {
                Some(left.child(if exact { *required } else { *candidate })?)
            } else {
                None
            };
            if let Some(item) = next {
                let child = Frame::new(item, right.child(*required)?);
                frames.push(child);
                continue;
            }
            false
        };
        frames.pop();
        result = Some(matched);
    }
    result.ok_or(Error::Syntax)
}
