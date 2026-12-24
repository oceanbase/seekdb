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

//! Connection-local SQL settings and the changes staged by an execution attempt.
//! The SQL layer notifies us only after the corresponding engine operation.

mod environment;
mod random;
pub use random::RandomStream;
mod state;
mod statement;

pub use environment::SettingScope;
pub use state::SessionState;
pub use statement::{SessionChanges, SessionError, StatementSession};
