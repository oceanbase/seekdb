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

//! Shared carrier for failures crossing module boundaries.
//! Local control flow can still use a concrete, exhaustively matched error.

use std::{error::Error as StdError, fmt, sync::Arc};

pub mod resource;
pub mod transaction;

pub type Result<T> = std::result::Result<T, Error>;

/// A parallel executor may deliver the same failure to several consumers.
/// Cloning shares the original error, including its typed source chain.
#[derive(Clone, Debug)]
pub struct Error(Arc<dyn StdError + Send + Sync>);

impl<E: StdError + Send + Sync + 'static> From<E> for Error {
    fn from(error: E) -> Self {
        Self(Arc::new(error))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl Error {
    pub fn is<E: StdError + 'static>(&self) -> bool {
        self.0.is::<E>()
    }

    pub fn downcast_ref<E: StdError + 'static>(&self) -> Option<&E> {
        self.0.downcast_ref()
    }

    /// Inspect causes for diagnosis. Retry decisions must respect the outer outcome.
    pub fn find<E: StdError + 'static>(&self) -> Option<&E> {
        let mut cause: &(dyn StdError + 'static) = self.0.as_ref();
        loop {
            if let Some(value) = cause.downcast_ref() {
                return Some(value);
            }
            cause = cause.source()?;
        }
    }
}
