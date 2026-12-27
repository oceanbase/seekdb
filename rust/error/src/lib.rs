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

use std::{error::Error as StdError, fmt};

pub mod resource;
pub mod transaction;

pub type Result<T> = std::result::Result<T, Error>;

/// Keep the original error and its typed source chain across module boundaries.
#[derive(Debug)]
pub struct Error(Box<dyn StdError + Send + Sync>);

impl<E: StdError + Send + Sync + 'static> From<E> for Error {
    // Share the allocation path for each error type across all callers of `?`.
    #[cold]
    #[inline(never)]
    fn from(error: E) -> Self {
        Self(Box::new(error))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl Error {
    /// Retain the original source when wrapping a failure in a domain error.
    pub fn into_boxed(self) -> Box<dyn StdError + Send + Sync> {
        self.0
    }

    pub fn downcast<E: StdError + Send + Sync + 'static>(self) -> std::result::Result<E, Self> {
        self.0.downcast::<E>().map(|value| *value).map_err(Self)
    }

    pub fn is<E: StdError + 'static>(&self) -> bool {
        self.0.is::<E>()
    }

    pub fn downcast_ref<E: StdError + 'static>(&self) -> Option<&E> {
        self.0.downcast_ref()
    }

    /// Inspect causes for diagnosis. Retry decisions must respect the outer outcome.
    pub fn find<E: StdError + 'static>(&self) -> Option<&E> {
        self.chain().find_map(|cause| cause.downcast_ref())
    }

    /// Iterate from the outermost error to its innermost cause.
    pub fn chain(&self) -> impl Iterator<Item = &(dyn StdError + 'static)> {
        let root: &(dyn StdError + 'static) = self.0.as_ref();
        std::iter::successors(Some(root), |cause| (*cause).source())
    }
}
