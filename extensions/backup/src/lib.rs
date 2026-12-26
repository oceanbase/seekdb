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

//! Coordinate the immutable snapshot, archive chain and optional final cut.
wit_bindgen::generate!({ path: "../wit", world: "backup" });
use oceanbase::recovery::storage;

struct Backup;

impl Guest for Backup {
    fn save(incremental: bool) {
        let output = storage::create();
        if incremental {
            storage::archive(&output);
        } else {
            storage::snapshot(&output);
        }
        storage::publish(output);
    }

    fn restore(archives: u32, through: Option<u64>) {
        storage::install(storage::open_verified(0));
        for i in 1..=archives {
            let target = if i == archives { through } else { None };
            storage::apply(storage::open_verified(i), target);
        }
    }

    fn replay() {
        storage::apply(storage::open_verified(0), None);
    }
}

export!(Backup);
