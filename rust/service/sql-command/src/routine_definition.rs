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

use sql_parser::{AccountIdentity, AccountNameForm, Node, StandaloneRoutineKind};

pub struct RoutineActor {
    pub username: Box<[u8]>,
    pub host: Box<[u8]>,
    pub superuser: bool,
    pub internal: bool,
}

pub struct RoutineDefiner<'a> {
    pub username: &'a [u8],
    pub host: &'a [u8],
    pub explicitly_named: bool,
}

pub trait RoutineDefinitionCapability {
    type Error;

    fn begin(&mut self) -> Result<RoutineActor, Self::Error>;
    fn bind_header(
        &mut self,
        kind: StandaloneRoutineKind,
        name: &Node,
        definer: RoutineDefiner<'_>,
        internal: bool,
    ) -> Result<(), Self::Error>;
    fn enter_definition_database(&mut self) -> Result<(), Self::Error>;
    fn store_body_source(&mut self) -> Result<(), Self::Error>;
    fn compile_return_type(&mut self, datatype: &Node) -> Result<(), Self::Error>;
    fn compile_parameters_and_characteristics(&mut self) -> Result<(), Self::Error>;
    fn analyze_body_dependencies(&mut self) -> Result<(), Self::Error>;
    fn restore_database(&mut self) -> Result<(), Self::Error>;
}

pub enum BindError<E> {
    Capability(E),
    DefinerDenied,
}

pub struct CreateRoutine {
    if_not_exists: bool,
}

pub enum RoutineSubmission<E> {
    Created,
    AlreadyExists(E),
    Failed(E),
}

pub enum RoutineOutcome {
    Created,
    Existing,
}

pub trait RoutineCreationService {
    type Error;
    fn submit(&mut self) -> RoutineSubmission<Self::Error>;
}

pub(crate) fn select_definer<'a>(
    definer: Option<AccountIdentity<'a>>,
    actor: &'a RoutineActor,
) -> Option<RoutineDefiner<'a>> {
    let Some(definer) = definer else {
        return Some(RoutineDefiner {
            username: &actor.username,
            host: &actor.host,
            explicitly_named: false,
        });
    };
    if definer.name_form == AccountNameForm::Identifier
        && definer.name.eq_ignore_ascii_case(b"current_user")
    {
        return Some(RoutineDefiner {
            username: &actor.username,
            host: &actor.host,
            explicitly_named: true,
        });
    }
    if definer.name != actor.username.as_ref() && !actor.superuser {
        return None;
    }
    let host = if !definer.has_host {
        if actor.superuser {
            b"%".as_slice()
        } else {
            &actor.host
        }
    } else {
        let current_account =
            definer.name == actor.username.as_ref() && definer.host == actor.host.as_ref();
        if definer.host == b"%" && !actor.superuser && !current_account {
            return None;
        }
        definer.host
    };
    Some(RoutineDefiner {
        username: definer.name,
        host,
        explicitly_named: true,
    })
}

impl CreateRoutine {
    pub fn bind<C: RoutineDefinitionCapability>(
        statement: &Node,
        capability: &mut C,
    ) -> Result<Option<Self>, BindError<C::Error>> {
        let Some(syntax) = statement.create_routine() else {
            return Ok(None);
        };
        let actor = capability.begin().map_err(BindError::Capability)?;
        let definer = select_definer(syntax.definer, &actor).ok_or(BindError::DefinerDenied)?;
        capability
            .bind_header(syntax.kind, syntax.name, definer, actor.internal)
            .map_err(BindError::Capability)?;
        let result = (|| {
            capability.enter_definition_database()?;
            capability.store_body_source()?;
            if let Some(return_type) = syntax.returns {
                capability.compile_return_type(return_type)?;
            }
            capability.compile_parameters_and_characteristics()?;
            capability.analyze_body_dependencies()
        })();
        let restored = capability.restore_database();
        result.and(restored).map_err(BindError::Capability)?;
        Ok(Some(Self {
            if_not_exists: syntax.if_not_exists,
        }))
    }

    pub fn execute<S: RoutineCreationService>(
        &self,
        service: &mut S,
    ) -> Result<RoutineOutcome, S::Error> {
        match service.submit() {
            RoutineSubmission::Created => Ok(RoutineOutcome::Created),
            RoutineSubmission::AlreadyExists(_) if self.if_not_exists => {
                Ok(RoutineOutcome::Existing)
            }
            RoutineSubmission::AlreadyExists(error) | RoutineSubmission::Failed(error) => {
                Err(error)
            }
        }
    }
}
