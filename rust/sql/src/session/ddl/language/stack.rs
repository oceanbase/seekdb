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

//! Diagnostic locations for active language calls.

use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    sync::Arc,
};

#[derive(Default)]
pub(in crate::session) struct RoutineStack {
    frames: RefCell<Vec<Frame>>,
    // Only the innermost call can move. Its latest static label is enough
    // until a nested call enters or a diagnostic inspects the stack.
    pending: Cell<Option<sql_spi::StatementLocation>>,
}

struct Frame {
    language: Arc<wasm_runtime::language::LanguageComponent>,
    signature: Arc<str>,
    line: usize,
    label: Cow<'static, str>,
}

pub(super) struct Entry<'a>(&'a RoutineStack);

impl Drop for Entry<'_> {
    fn drop(&mut self) {
        self.0.pending.set(None);
        self.0.frames.borrow_mut().pop();
    }
}

impl RoutineStack {
    pub(super) fn is_empty(&self) -> bool {
        self.frames.borrow().is_empty()
    }

    pub(super) fn is_top_level(&self) -> bool {
        self.frames.borrow().len() == 1
    }

    pub(super) fn enter(
        &self,
        handler: &crate::languages::Handler,
        signature: Arc<str>,
    ) -> Entry<'_> {
        self.publish();
        self.frames.borrow_mut().push(Frame {
            language: handler.component.clone(),
            signature,
            line: 0,
            label: "statement block".into(),
        });
        Entry(self)
    }

    #[inline]
    pub(super) fn mark(&self, site: &sql_spi::StatementLocation) {
        self.pending.set(Some(*site));
    }

    pub(super) fn location(&self, line: usize, label: &str) {
        self.pending.set(None);
        if let Some(frame) = self.frames.borrow_mut().last_mut() {
            frame.line = line;
            label.clone_into(frame.label.to_mut());
        }
    }

    fn publish(&self) {
        if let Some(sql_spi::StatementLocation { line, label }) = self.pending.take() {
            if let Some(frame) = self.frames.borrow_mut().last_mut() {
                frame.line = line;
                frame.label = label.into();
            }
        }
    }

    pub(super) fn context(&self) -> String {
        self.publish();
        self.frames
            .borrow()
            .iter()
            .rev()
            .map(|frame| {
                frame
                    .language
                    .context(&frame.signature, frame.line, &frame.label)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}
