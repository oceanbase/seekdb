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

const CUSTOM_SAMPLES: i64 = 5;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Auto,
    ForceGeneric,
    ForceCustom,
}

/// A reusable template needs either a parameter-independent path or
/// an estimate that can be compared with custom executions in auto mode.
#[derive(Clone, Copy)]
pub enum TemplateCost {
    Stable,
    Estimated(f64),
}

impl Mode {
    pub fn try_generic(self, usage: &PlanStatistics, cost: TemplateCost) -> bool {
        match self {
            Self::ForceGeneric => true,
            Self::ForceCustom => false,
            Self::Auto if usage.custom() < CUSTOM_SAMPLES => false,
            Self::Auto => match cost {
                TemplateCost::Stable => true,
                TemplateCost::Estimated(cost) => usage.prefer_generic(cost),
            },
        }
    }
}

#[derive(Default)]
pub struct PlanStatistics {
    generic: AtomicI64,
    custom: AtomicI64,
    custom_cost: AtomicI64,
    cost_samples: AtomicI64,
}

impl PlanStatistics {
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
pub struct PlanDecision {
    usage: Arc<PlanStatistics>,
    generic: bool,
    // Only custom costs contribute samples. A generic estimate is retained
    // with the template for the next auto decision.
    cost: Option<f64>,
}

impl PlanDecision {
    pub fn new(usage: &Arc<PlanStatistics>, generic: bool, cost: Option<f64>) -> Self {
        Self {
            usage: usage.clone(),
            generic,
            cost,
        }
    }

    pub fn generic(usage: &Arc<PlanStatistics>) -> Self {
        Self::new(usage, true, None)
    }

    pub fn is_generic(&self) -> bool {
        self.generic
    }

    pub fn template_cost(&self, stable: bool) -> Option<TemplateCost> {
        match (self.generic, self.cost) {
            (true, Some(cost)) => Some(TemplateCost::Estimated(cost)),
            (true, None) if stable => Some(TemplateCost::Stable),
            _ => None,
        }
    }

    pub fn record(&self) {
        if let Some(cost) = self.cost.filter(|_| !self.generic) {
            self.usage.record_cost(cost);
        }
        self.usage.record(self.generic);
    }
}
