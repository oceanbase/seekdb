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

pub(crate) trait SqlNumber: Sized {
    fn sql_add(self, rhs: Self) -> Self;
    fn sql_abs(self) -> Self;
}

// Trap directly so integer overflow never wraps or requires WASI for panic output.
macro_rules! signed {
    ($ty:ty) => {
        impl SqlNumber for $ty {
            fn sql_add(self, rhs: Self) -> Self {
                self.checked_add(rhs)
                    .unwrap_or_else(|| core::arch::wasm32::unreachable())
            }

            fn sql_abs(self) -> Self {
                self.checked_abs()
                    .unwrap_or_else(|| core::arch::wasm32::unreachable())
            }
        }
    };
}

macro_rules! float {
    ($ty:ty) => {
        impl SqlNumber for $ty {
            fn sql_add(self, rhs: Self) -> Self {
                self + rhs
            }

            fn sql_abs(self) -> Self {
                self.abs()
            }
        }
    };
}

signed!(i32);
signed!(i64);
float!(f32);
float!(f64);
