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

use std::fmt;
use std::num::NonZeroU64;

const MAX_SCN: u64 = (1 << 62) - 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Role {
    Primary,
    Standby,
    Restore,
}

impl Role {
    fn parse(text: &str) -> Option<Self> {
        [Self::Primary, Self::Standby, Self::Restore]
            .into_iter()
            .find(|role| role.name().eq_ignore_ascii_case(text))
    }

    fn name(self) -> &'static str {
        match self {
            Self::Primary => "PRIMARY",
            Self::Standby => "STANDBY",
            Self::Restore => "RESTORE",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RoleState {
    active: Role,
    transition: Option<(Role, NonZeroU64)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartupRecovery {
    Stable(Role),
    CommitDemotion,
    ResumePromotion,
}

impl RoleState {
    pub fn stable(active: Role) -> Self {
        Self {
            active,
            transition: None,
        }
    }

    pub fn preparing(active: Role, pending: Role, scn: u64) -> Option<Self> {
        if active == pending || active == Role::Restore || pending == Role::Restore || scn > MAX_SCN
        {
            return None;
        }
        Some(Self {
            active,
            transition: Some((pending, NonZeroU64::new(scn)?)),
        })
    }

    pub fn active(self) -> Role {
        self.active
    }

    pub fn transition(self) -> Option<(Role, NonZeroU64)> {
        self.transition
    }

    pub fn startup_recovery(self) -> StartupRecovery {
        match self.transition {
            None => StartupRecovery::Stable(self.active),
            Some((Role::Standby, _)) => StartupRecovery::CommitDemotion,
            // A pending role can only be Standby or Primary.
            Some(_) => StartupRecovery::ResumePromotion,
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        let mut fields = text.split(':');
        let active = Role::parse(fields.next()?)?;
        let second = fields.next()?;
        match (fields.next(), fields.next(), fields.next()) {
            (None, None, None) if second.eq_ignore_ascii_case("NORMAL") => {
                Some(Self::stable(active))
            }
            (Some(status), Some("0"), None)
                if status.eq_ignore_ascii_case("NORMAL")
                    && second.eq_ignore_ascii_case("INVALID") =>
            {
                Some(Self::stable(active))
            }
            (Some(status), Some(scn), None) if status.eq_ignore_ascii_case("PREPARING") => {
                Self::preparing(active, Role::parse(second)?, scn.parse().ok()?)
            }
            _ => None,
        }
    }
}

impl fmt::Display for RoleState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let active = self.active.name();
        match self.transition {
            None => write!(formatter, "{active}:INVALID:NORMAL:0"),
            Some((pending, scn)) => {
                write!(formatter, "{active}:{}:PREPARING:{scn}", pending.name())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_commits_demotion_and_defers_promotion_until_replay() {
        assert_eq!(
            RoleState::stable(Role::Restore).startup_recovery(),
            StartupRecovery::Stable(Role::Restore)
        );
        assert_eq!(
            RoleState::preparing(Role::Primary, Role::Standby, 42)
                .unwrap()
                .startup_recovery(),
            StartupRecovery::CommitDemotion
        );
        assert_eq!(
            RoleState::preparing(Role::Standby, Role::Primary, 42)
                .unwrap()
                .startup_recovery(),
            StartupRecovery::ResumePromotion
        );
    }

    #[test]
    fn round_trips_active_roles_and_both_cutover_directions() {
        for record in [
            "PRIMARY:INVALID:NORMAL:0",
            "RESTORE:INVALID:NORMAL:0",
            "STANDBY:INVALID:NORMAL:0",
            "PRIMARY:STANDBY:PREPARING:42",
            "STANDBY:PRIMARY:PREPARING:4611686018427387903",
        ] {
            let state = RoleState::parse(record).unwrap();
            assert_eq!(state.to_string(), record);
            assert_eq!(RoleState::parse(&state.to_string()), Some(state));
        }
        assert_eq!(
            RoleState::parse("standby:normal"),
            Some(RoleState::stable(Role::Standby))
        );
    }

    #[test]
    fn rejects_incoherent_roles_phases_and_boundaries() {
        for record in [
            "INVALID:NORMAL",
            "PRIMARY:STANDBY:NORMAL:0",
            "PRIMARY:INVALID:NORMAL:42",
            "PRIMARY:PRIMARY:PREPARING:42",
            "RESTORE:STANDBY:PREPARING:42",
            "PRIMARY:RESTORE:PREPARING:42",
            "STANDBY:PRIMARY:PREPARING:0",
            "STANDBY:PRIMARY:PREPARING:4611686018427387904",
            "STANDBY:PRIMARY:PREPARING:42:trailing",
        ] {
            assert_eq!(RoleState::parse(record), None, "{record}");
        }
    }
}
