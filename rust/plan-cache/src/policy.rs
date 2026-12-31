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
    fn try_generic(self, usage: &PlanStatistics, cost: TemplateCost) -> bool {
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

/// Only custom estimates contribute samples. A generic estimate belongs
/// to the reusable template. Forced generic plans may have no estimate.
enum Selection {
    Custom(Option<f64>),
    Generic(Option<TemplateCost>),
}

/// A decision belongs to one planning attempt. Discarding an attempt after
/// a lock or snapshot retry must not update the statement's statistics.
pub struct PlanDecision {
    usage: Arc<PlanStatistics>,
    mode: Mode,
    selection: Selection,
}

impl PlanDecision {
    pub fn new(usage: &Arc<PlanStatistics>, mode: Mode, has_parameters: bool) -> Self {
        let selection = if !has_parameters {
            Selection::Generic(Some(TemplateCost::Stable))
        } else if mode == Mode::ForceGeneric {
            Selection::Generic(None)
        } else {
            Selection::Custom(None)
        };
        Self {
            usage: usage.clone(),
            mode,
            selection,
        }
    }

    pub fn is_generic(&self) -> bool {
        matches!(self.selection, Selection::Generic(_))
    }

    pub fn allows(&self, cost: TemplateCost) -> bool {
        self.is_generic() || self.mode.try_generic(&self.usage, cost)
    }

    /// Cached templates and newly planned paths use the same comparison.
    pub fn consider(&mut self, cost: TemplateCost) -> bool {
        if !self.allows(cost) {
            return false;
        }
        self.selection = Selection::Generic(Some(cost));
        true
    }

    pub fn set_custom_cost(&mut self, cost: f64) {
        if let Selection::Custom(sample) = &mut self.selection {
            *sample = Some(cost);
        }
    }

    pub fn template_cost(&self) -> Option<TemplateCost> {
        match self.selection {
            Selection::Generic(cost) => cost,
            Selection::Custom(_) => None,
        }
    }

    pub fn record(&self) {
        if let Selection::Custom(Some(cost)) = self.selection {
            self.usage.record_cost(cost);
        }
        self.usage.record(self.is_generic());
    }
}
