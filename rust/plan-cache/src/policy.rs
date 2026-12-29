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

//! One decision policy for new plans and already cached templates.
//! Usage lives as long as the prepared statement, independently of eviction.

use std::sync::{
    atomic::{AtomicI64, Ordering},
    Arc,
};
use variables::{Key, SessionSettings, Value};

const CUSTOM_SAMPLES: i64 = 5;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Auto,
    ForceGeneric,
    ForceCustom,
}

impl Mode {
    pub fn from_settings(settings: &SessionSettings) -> Self {
        match settings.get(Key::PlanCacheMode) {
            Some(Value::Text(mode)) if mode == "force_generic_plan" => Self::ForceGeneric,
            Some(Value::Text(mode)) if mode == "force_custom_plan" => Self::ForceCustom,
            _ => Self::Auto,
        }
    }

    /// A missing cost denotes a runtime key with a stable access path or
    /// the initial check before looking up a template's saved estimate.
    pub fn try_generic(self, usage: &PlanUsage, cost: Option<f64>) -> bool {
        match self {
            Self::ForceGeneric => true,
            Self::ForceCustom => false,
            Self::Auto => {
                usage.custom() >= CUSTOM_SAMPLES
                    && cost.is_none_or(|cost| usage.prefer_generic(cost))
            }
        }
    }
}

#[derive(Default)]
pub struct PlanUsage {
    generic: AtomicI64,
    custom: AtomicI64,
    custom_cost: AtomicI64,
    cost_samples: AtomicI64,
}

impl PlanUsage {
    pub fn generic(&self) -> i64 {
        self.generic.load(Ordering::Relaxed)
    }
    pub fn custom(&self) -> i64 {
        self.custom.load(Ordering::Relaxed)
    }

    pub fn record(&self, generic: bool) {
        let counter = if generic { &self.generic } else { &self.custom };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    fn prefer_generic(&self, cost: f64) -> bool {
        let samples = self.cost_samples.load(Ordering::Relaxed);
        let total = self.custom_cost.load(Ordering::Relaxed) as f64 / 1000.0;
        samples >= CUSTOM_SAMPLES && cost < total / samples as f64
    }

    fn record_cost(&self, cost: f64) {
        // The custom plan is rebuilt each time. Charge 1000 operator
        // evaluations per relation plus 1000 for the query itself.
        self.custom_cost
            .fetch_add(((cost + 5.0) * 1000.0).round() as i64, Ordering::Relaxed);
        self.cost_samples.fetch_add(1, Ordering::Relaxed);
    }
}

/// Compilation can be repeated after a conflicting DDL or when a read
/// needs a transaction owner. Charge only the plan retained for execution.
pub struct PlanChoice {
    usage: Arc<PlanUsage>,
    pub generic: bool,
    // Only custom costs contribute samples. A generic estimate is retained
    // with the template for the next auto decision.
    cost: Option<f64>,
}

impl PlanChoice {
    pub fn new(usage: &Arc<PlanUsage>, generic: bool, cost: Option<f64>) -> Self {
        Self {
            usage: usage.clone(),
            generic,
            cost,
        }
    }

    pub fn generic(usage: &Arc<PlanUsage>) -> Self {
        Self::new(usage, true, None)
    }

    pub fn scan_cost(&self) -> Option<f64> {
        self.cost.filter(|_| self.generic)
    }

    pub fn record(&self) {
        if let Some(cost) = self.cost.filter(|_| !self.generic) {
            self.usage.record_cost(cost);
        }
        self.usage.record(self.generic);
    }
}
