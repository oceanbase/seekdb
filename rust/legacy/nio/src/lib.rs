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

//! Nonblocking transports and readiness primitives for network services.

#[cfg(feature = "memory-transport")]
pub mod memory;
#[cfg(feature = "native-network")]
pub mod native;

#[derive(Clone, Copy, Default)]
pub struct TcpKeepaliveConfig {
    pub enabled: bool,
    pub idle: u32,
    pub interval: u32,
    pub count: u32,
}
