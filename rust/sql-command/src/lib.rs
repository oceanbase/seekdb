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

mod bridge;
pub mod database_recycle;

use sql_parser::{Node, NodeKind};

/// A bound management command owns its inputs and can outlive the syntax tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagementCommand {
    SuspendMerge,
    ResumeMerge,
    ClearMergeError,
}

/// Operations supplied by the service that owns compaction state.
pub trait MergeService {
    type Error;

    fn suspend_merge(&mut self) -> Result<(), Self::Error>;
    fn resume_merge(&mut self) -> Result<(), Self::Error>;
    fn clear_merge_error(&mut self) -> Result<(), Self::Error>;
}

impl ManagementCommand {
    pub fn bind(statement: &Node) -> Option<Self> {
        match statement.kind() {
            NodeKind::SuspendMerge => Some(Self::SuspendMerge),
            NodeKind::ResumeMerge => Some(Self::ResumeMerge),
            NodeKind::ClearMergeError => Some(Self::ClearMergeError),
            _ => None,
        }
    }

    pub fn execute<S: MergeService>(&self, service: &mut S) -> Result<(), S::Error> {
        match self {
            Self::SuspendMerge => service.suspend_merge(),
            Self::ResumeMerge => service.resume_merge(),
            Self::ClearMergeError => service.clear_merge_error(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sql_parser::{parse, ParseMode, SqlMode, StackBounds};

    #[derive(Default)]
    struct MergeState {
        suspended: bool,
        has_error: bool,
    }

    impl MergeService for MergeState {
        type Error = &'static str;

        fn suspend_merge(&mut self) -> Result<(), Self::Error> {
            self.suspended = true;
            Ok(())
        }

        fn resume_merge(&mut self) -> Result<(), Self::Error> {
            self.suspended = false;
            Ok(())
        }

        fn clear_merge_error(&mut self) -> Result<(), Self::Error> {
            if self.suspended {
                return Err("service unavailable");
            }
            self.has_error = false;
            Ok(())
        }
    }

    fn bind(sql: &[u8]) -> Option<ManagementCommand> {
        let parsed = parse(
            sql,
            SqlMode::default(),
            ParseMode::Sql,
            StackBounds {
                low: 0,
                high: usize::MAX,
            },
        )
        .expect("valid SQL");
        ManagementCommand::bind(parsed.root())
    }

    #[test]
    fn executes_bound_merge_commands() {
        let suspend = bind(b"ALTER SYSTEM SUSPEND MERGE").unwrap();
        let resume = bind(b"ALTER SYSTEM RESUME MERGE").unwrap();
        let clear_error = bind(b"ALTER SYSTEM CLEAR MERGE ERROR").unwrap();
        assert!(bind(b"SELECT 1").is_none());

        let mut state = MergeState {
            suspended: false,
            has_error: true,
        };
        suspend.execute(&mut state).unwrap();
        assert!(state.suspended);
        assert_eq!(clear_error.execute(&mut state), Err("service unavailable"));
        assert!(state.has_error);
        resume.execute(&mut state).unwrap();
        assert!(!state.suspended);
        clear_error.execute(&mut state).unwrap();
        assert!(!state.has_error);
    }
}
