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

//! Character encodings, SQL text comparison and trailing-space policy.
mod character_set;
mod collation;
pub mod substring;
mod utf8;

pub use character_set::{CharacterSet, EncodingError};
pub use collation::{Padding, TextCollation};
pub use utf8::{decode as decode_utf8, decode_owned as decode_utf8_owned};
