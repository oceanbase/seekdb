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

//! A deliberately faulty component for the recovery integration suite.
wit_bindgen::generate!({ path: "../wit", world: "backup" });
use oceanbase::recovery::storage;

struct Faults;

impl Guest for Faults {
    fn save(incremental: bool) {
        let output = storage::create();
        if incremental {
            storage::archive(&output);
        } else {
            storage::snapshot(&output);
        }
        storage::publish(output);
        if incremental {
            loop {
                core::hint::spin_loop();
            }
        }
        core::arch::wasm32::unreachable()
    }

    fn restore(_archives: u32, _through: Option<u64>) {
        // Return success without applying the required suffix.
        storage::install(storage::open_verified(0));
    }

    fn replay() {
        // A replay job has no output capability.
        drop(storage::create());
    }
}

export!(Faults);
