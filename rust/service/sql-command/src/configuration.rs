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

use sql_parser::{ConfigurationAction, ConfigurationSyntax, Node};

#[derive(Debug)]
pub struct Parameter {
    pub name: Box<[u8]>,
    pub update: ParameterUpdate,
}

#[derive(Debug)]
pub enum ParameterUpdate {
    Set {
        value: Box<[u8]>,
        comment: Box<[u8]>,
    },
    Reset {
        default_value: Box<[u8]>,
    },
}

pub struct ResolvedSetting {
    pub name: Box<[u8]>,
    pub value: Box<[u8]>,
    pub value_capacity: usize,
    pub comment_capacity: usize,
}

pub trait ConfigurationValues {
    type Error;

    fn resolve_option(
        &mut self,
        option: &ConfigurationSyntax<'_>,
    ) -> Result<ResolvedSetting, Self::Error>;
}

pub enum BindError<E> {
    Values(E),
    ValueTooLong,
    UnknownParameter,
    InvalidOrganization,
}

#[derive(Debug)]
pub struct Configuration(Vec<Parameter>);

pub trait ConfigurationService {
    type Error;

    fn update(&mut self, parameters: &[Parameter]) -> Result<(), Self::Error>;
}

impl Configuration {
    pub fn bind<V: ConfigurationValues>(
        node: &Node,
        values: &mut V,
    ) -> Result<Option<Self>, BindError<V::Error>> {
        let Some(options) = node.configuration() else {
            return Ok(None);
        };
        let mut parameters = Vec::new();
        for option in options {
            let ResolvedSetting {
                name,
                value,
                value_capacity,
                comment_capacity,
            } = values.resolve_option(&option).map_err(BindError::Values)?;
            let update = match option.action {
                ConfigurationAction::Set { comment, .. } => {
                    if value.len() >= value_capacity || comment.len() >= comment_capacity {
                        return Err(BindError::ValueTooLong);
                    }
                    let value = c_text(&value);
                    if name.as_ref() == b"default_table_organization"
                        && !value.eq_ignore_ascii_case(b"index")
                        && !value.eq_ignore_ascii_case(b"heap")
                    {
                        return Err(BindError::InvalidOrganization);
                    }
                    ParameterUpdate::Set {
                        value: value.into(),
                        comment: c_text(comment).into(),
                    }
                }
                ConfigurationAction::Reset => {
                    let name =
                        std::str::from_utf8(&name).map_err(|_| BindError::UnknownParameter)?;
                    let metadata = config::config::find(name).ok_or(BindError::UnknownParameter)?;
                    let value = metadata.default.as_bytes();
                    if value.len() >= value_capacity {
                        return Err(BindError::ValueTooLong);
                    }
                    ParameterUpdate::Reset {
                        default_value: value.into(),
                    }
                }
            };
            parameters.push(Parameter { name, update });
        }
        Ok(Some(Self(parameters)))
    }

    pub fn execute<S: ConfigurationService>(&self, service: &mut S) -> Result<(), S::Error> {
        service.update(&self.0)
    }
}

fn c_text(bytes: &[u8]) -> &[u8] {
    bytes.split(|&byte| byte == 0).next().unwrap_or_default()
}
