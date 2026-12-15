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

// Bootstrap, rewrite and commit share a single step sequence, including
// when a recovery test stops at the Nth step across module boundaries.
/// Only instrumented recovery-test servers respond to fault requests.
#[inline]
pub fn catalog_step(label: &'static str) {
    #[cfg(feature = "catalog-test")]
    {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            OnceLock,
        };
        static TARGET: OnceLock<Option<(String, usize)>> = OnceLock::new();
        static TOTAL: AtomicUsize = AtomicUsize::new(0);
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let target = TARGET.get_or_init(|| {
            let spec = std::env::var("SEEKDB_TEST_CRASH").ok()?;
            let (name, step) = spec.split_once(':')?;
            Some((name.to_owned(), step.parse().ok()?))
        });
        let Some((name, step)) = target else { return };
        let total = TOTAL.fetch_add(1, Ordering::Relaxed) + 1;
        if (name == label || name == "*") && CALLS.fetch_add(1, Ordering::Relaxed) + 1 == *step {
            eprintln!("catalog crash point {label} at step {step} total {total}");
            std::process::exit(86);
        }
    }
    #[cfg(not(feature = "catalog-test"))]
    let _ = label;
}
