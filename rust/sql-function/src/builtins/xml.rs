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


use crate::{FunctionCall, FunctionError};
use values::ScalarValue;
use xml_parser::{Event, EventHandler, ParseMode, ParseOptions};

struct SyntaxCheck;

impl EventHandler for SyntaxCheck {
    type Error = std::convert::Infallible;
    fn on_event(&mut self, _: Event<'_>) -> Result<(), Self::Error> {
        Ok(())
    }
}

fn valid(input: &str, mode: ParseMode) -> bool {
    let options = ParseOptions {
        syntax_check: true,
        content_allow_xml_decl: true,
        ..ParseOptions::default()
    };
    xml_parser::parse(input.as_bytes(), mode, options, &mut SyntaxCheck).is_ok()
}

pub(super) fn check_content(input: &str) -> Result<(), FunctionError> {
    if valid(input, ParseMode::Content) {
        Ok(())
    } else {
        Err(FunctionError::InvalidText)
    }
}

pub(crate) fn xml_is_document(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    Ok(ScalarValue::boolean(valid(&call.text(0)?, ParseMode::Document)))
}

pub(crate) fn xmlconcat2(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    if call.value(0)?.is_null() { return Ok(call.value(1)?.clone()); }
    if call.value(1)?.is_null() { return Ok(call.value(0)?.clone()); }
    let mut result = String::new();
    for index in 0..2 {
        let input = call.text(index)?;
        let content = input.strip_prefix("<?xml").filter(|tail| tail.starts_with(char::is_whitespace))
            .and_then(|tail| tail.split_once("?>")).map_or(input.as_ref(), |(_, rest)| rest);
        result.push_str(content);
    }
    check_content(&result)?;
    Ok(super::cast::text(result))
}
