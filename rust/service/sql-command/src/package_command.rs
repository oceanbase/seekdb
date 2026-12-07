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

use crate::routine_mutation::RoutineName;
use sql_parser::{Node, PackageAction, PackagePart};

pub trait PackageCatalog {
    type Error;

    fn name(&self, name: &Node, creating: bool) -> Result<RoutineName, Self::Error>;
}

pub struct PackageDefinition {
    pub replace: bool,
    pub invoker_rights: bool,
    pub mismatched_label: Option<Box<[u8]>>,
}

pub enum PackageChange {
    Create(PackageDefinition),
    Drop,
}

pub struct PackageCommand {
    pub target: RoutineName,
    pub part: PackagePart,
    pub change: PackageChange,
}

pub struct PackagePrivileges {
    pub create_routine: bool,
    pub alter_routine: bool,
}

pub trait PackageService {
    type Error;

    fn publish_definition(&mut self) -> Result<(), Self::Error>;
    fn drop_package(&mut self, target: &RoutineName, part: PackagePart) -> Result<(), Self::Error>;
}

impl PackageCommand {
    pub fn bind<C: PackageCatalog>(
        statement: &Node,
        catalog: &C,
    ) -> Result<Option<Self>, C::Error> {
        let Some(syntax) = statement.package_command() else {
            return Ok(None);
        };
        let target = catalog.name(
            syntax.name,
            matches!(syntax.action, PackageAction::Create { .. }),
        )?;
        let change = match syntax.action {
            PackageAction::Create {
                replace,
                end_name,
                invoker_rights,
            } => PackageChange::Create(PackageDefinition {
                replace,
                invoker_rights,
                mismatched_label: end_name
                    .filter(|label| !target.name.eq_ignore_ascii_case(label))
                    .map(Box::from),
            }),
            PackageAction::Drop => PackageChange::Drop,
        };
        Ok(Some(Self {
            target,
            part: syntax.part,
            change,
        }))
    }

    pub fn privileges(&self) -> PackagePrivileges {
        match &self.change {
            PackageChange::Create(options) => PackagePrivileges {
                create_routine: true,
                alter_routine: options.replace || self.part == PackagePart::Body,
            },
            PackageChange::Drop => PackagePrivileges {
                create_routine: false,
                alter_routine: true,
            },
        }
    }

    pub fn execute<S: PackageService>(&self, service: &mut S) -> Result<(), S::Error> {
        match self.change {
            PackageChange::Create(_) => service.publish_definition(),
            PackageChange::Drop => service.drop_package(&self.target, self.part),
        }
    }
}
