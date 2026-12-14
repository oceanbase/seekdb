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

pub(crate) fn fold_u32(checksum: &mut u16, value: u32) {
    *checksum ^= value as u16;
    *checksum ^= (value >> 16) as u16;
}

pub(crate) fn fold_u64(checksum: &mut u16, value: u64) {
    fold_u32(checksum, value as u32);
    fold_u32(checksum, (value >> 32) as u32);
}
