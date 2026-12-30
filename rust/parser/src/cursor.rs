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

use crate::{Node, NodeKind};

pub use sql_types::query::CursorMotion;

#[derive(Clone, Copy)]
pub enum CursorOption {
    Scroll = 1,
    NoScroll = 2,
    Binary = 4,
    Asensitive = 8,
    Insensitive = 16,
    Hold = 32,
}

pub enum CursorCommand<'a> {
    Fetch {
        name: &'a str,
        motion: CursorMotion,
        is_move: bool,
    },
    Close(Option<&'a str>),
}

impl Node {
    pub fn cursor_option(&self, option: CursorOption) -> bool {
        self.kind == NodeKind::PgDeclareCursor && self.value & option as u64 != 0
    }

    pub fn cursor_binary(&self) -> bool {
        self.cursor_option(CursorOption::Binary)
    }

    pub fn cursor_hold(&self) -> bool {
        self.cursor_option(CursorOption::Hold)
    }

    pub fn cursor_scroll(&self) -> Option<bool> {
        if self.cursor_option(CursorOption::Scroll) {
            Some(true)
        } else {
            self.cursor_option(CursorOption::NoScroll).then_some(false)
        }
    }

    pub fn cursor_command(&self) -> Option<CursorCommand<'_>> {
        let name = self.text.as_str();
        let is_move = match self.kind {
            NodeKind::PgCloseCursor => {
                return Some(CursorCommand::Close((!name.is_empty()).then_some(name)))
            }
            NodeKind::PgFetchCursor | NodeKind::PgFetchBackward => false,
            NodeKind::PgMoveCursor | NodeKind::PgMoveBackward => true,
            _ => return None,
        };
        let motion = match self.children.first() {
            None => {
                let count = i64::try_from(self.value).unwrap_or(i64::MAX);
                CursorMotion::Traverse(if self.fetch_backward() { -count } else { count })
            },
            Some(dir) => match dir.kind {
                NodeKind::CursorAbsolute => CursorMotion::Absolute(dir.value as i64),
                NodeKind::CursorRelative => CursorMotion::Relative(dir.value as i64),
                NodeKind::CursorTraverse => CursorMotion::Traverse(dir.value as i64),
                _ => return None,
            },
        };
        Some(CursorCommand::Fetch {
            name,
            motion,
            is_move,
        })
    }
}
