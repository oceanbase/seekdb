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

use crate::CancellationToken;
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, OnceLock, Weak,
};

type Registry = HashMap<u64, Vec<Weak<AtomicBool>>>;

fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn register(resource_group: u64, cancellation: &CancellationToken) {
    let mut registry = registry().lock().unwrap();
    let tokens = registry.entry(resource_group).or_default();
    tokens.retain(|token| token.strong_count() > 0);
    tokens.push(Arc::downgrade(&cancellation.cancelled));
}

pub(crate) fn cancel(resource_group: u64) {
    let mut registry = registry().lock().unwrap();
    if let Some(tokens) = registry.remove(&resource_group) {
        for token in tokens.into_iter().filter_map(|token| token.upgrade()) {
            token.store(true, Ordering::Release);
        }
    }
}

pub(crate) fn unregister(resource_group: u64, cancellation: &CancellationToken) {
    let mut registry = registry().lock().unwrap();
    if let Some(tokens) = registry.get_mut(&resource_group) {
        tokens.retain(|token| {
            token
                .upgrade()
                .is_some_and(|token| !Arc::ptr_eq(&token, &cancellation.cancelled))
        });
        if tokens.is_empty() {
            registry.remove(&resource_group);
        }
    }
}
