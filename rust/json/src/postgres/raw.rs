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

//! Original text slices for operators that must preserve spelling or
//! duplicate keys. A child span is available when its closing token arrives.
use super::{
    escape, quoted,
    syntax::{self, Event},
    Error,
};
use std::{borrow::Cow, collections::BTreeMap};

pub(super) fn document(input: &str) -> Result<&str, Error> {
    super::validate(input)?;
    Ok(input.trim())
}

pub(super) fn fields(input: &str) -> Result<Vec<(String, &str)>, Error> {
    let mut fields = Vec::new();
    let mut key = None;
    syntax::parse(input, usize::MAX, false, |event, depth, raw| {
        match (depth, event) {
            (0, Event::Container { object: true, .. }) => (),
            (0, _) => return Err(Error::Syntax),
            (1, Event::Key(_)) => key = Some(escape::unquote(raw)?.into_owned()),
            (1, _) => fields.push((key.take().ok_or(Error::Syntax)?, raw)),
            _ => (),
        }
        Ok(())
    })?;
    Ok(fields)
}

pub(super) fn array<'a>(input: &'a str, mut add: impl FnMut(&'a str)) -> Result<usize, Error> {
    let mut len = 0;
    syntax::parse(input, usize::MAX, false, |event, depth, raw| {
        match (depth, event) {
            (
                0,
                Event::Container {
                    object: false,
                    count,
                },
            ) => len = count,
            (0, _) => return Err(Error::Syntax),
            (1, _) => add(raw),
            _ => (),
        }
        Ok(())
    })?;
    Ok(len)
}

// Edits only own the changed child. The other values borrow the original
// input until the edited container has been written.
pub(super) fn editable_array(input: &str) -> Result<Vec<Cow<'_, str>>, Error> {
    let mut items = Vec::new();
    array(input, |value| items.push(Cow::Borrowed(value)))?;
    Ok(items)
}

pub(super) fn editable_object(input: &str) -> Result<BTreeMap<String, Cow<'_, str>>, Error> {
    Ok(fields(input)?
        .into_iter()
        .map(|(k, v)| (k, Cow::Borrowed(v)))
        .collect())
}

pub(super) fn write_array(items: &[Cow<'_, str>]) -> String {
    let mut out = String::from("[");
    for (i, item) in items.iter().enumerate() {
        if i != 0 {
            out.push(',');
        }
        out.push_str(item);
    }
    out.push(']');
    out
}

pub(super) fn write_object(fields: &BTreeMap<String, Cow<'_, str>>) -> Result<String, Error> {
    let mut out = String::from("{");
    for (i, (key, value)) in fields.iter().enumerate() {
        if i != 0 {
            out.push(',');
        }
        quoted(key, &mut out)?;
        out.push(':');
        out.push_str(value);
    }
    out.push('}');
    Ok(out)
}
