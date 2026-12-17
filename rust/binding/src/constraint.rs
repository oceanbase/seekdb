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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CheckKind {
    Expression,
    NotNull,
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Validation {
    Unvalidated,
    Validated,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CheckPlan {
    Skip,
    DisabledValidated,
    Bind { optimizer_flags: u8 },
}

pub(crate) fn plan_check(
    kind: CheckKind, enabled: bool, validation: Validation, rely: bool, for_optimizer: bool,
) -> CheckPlan {
    if kind == CheckKind::Other {
        return CheckPlan::Skip;
    }
    if !for_optimizer && !enabled && validation == Validation::Validated {
        return CheckPlan::DisabledValidated;
    }
    if kind == CheckKind::NotNull
        || (!enabled && validation == Validation::Unvalidated && (!for_optimizer || !rely))
    {
        return CheckPlan::Skip;
    }
    let optimizer_flags = if for_optimizer {
        // These bits are consumed by CheckConstraintFlag in the optimizer.
        u8::from(enabled) | (u8::from(validation == Validation::Validated) << 1) | (u8::from(rely) << 2)
    } else {
        0
    };
    CheckPlan::Bind { optimizer_flags }
}

#[cfg(test)]
mod tests {
    use super::{CheckKind, CheckPlan, Validation, plan_check};

    #[test]
    fn disabled_validated_constraints_reject_writes_before_skipping_not_null() {
        for kind in [CheckKind::Expression, CheckKind::NotNull] {
            assert_eq!(plan_check(kind, false, Validation::Validated, false, false),
                       CheckPlan::DisabledValidated);
        }
        assert_eq!(plan_check(CheckKind::Expression, false, Validation::Validated, false, true),
                   CheckPlan::Bind { optimizer_flags: 2 });
        assert_eq!(plan_check(CheckKind::NotNull, false, Validation::Validated, false, true),
                   CheckPlan::Skip);
        assert_eq!(plan_check(CheckKind::Other, false, Validation::Validated, false, false),
                   CheckPlan::Skip);
    }

    #[test]
    fn unvalidated_disabled_checks_only_reach_the_optimizer_when_reliable() {
        assert_eq!(plan_check(CheckKind::Expression, false, Validation::Unvalidated, true, false),
                   CheckPlan::Skip);
        assert_eq!(plan_check(CheckKind::Expression, false, Validation::Unvalidated, false, true),
                   CheckPlan::Skip);
        assert_eq!(plan_check(CheckKind::Expression, false, Validation::Unvalidated, true, true),
                   CheckPlan::Bind { optimizer_flags: 4 });
        assert_eq!(plan_check(CheckKind::Expression, true, Validation::Validated, true, true),
                   CheckPlan::Bind { optimizer_flags: 7 });
        assert_eq!(plan_check(CheckKind::Expression, false, Validation::Other, false, false),
                   CheckPlan::Bind { optimizer_flags: 0 });
    }
}
