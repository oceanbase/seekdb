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

use catalog_storage::{Edit, LockObject, ObjectLockMode, SchemaChange};

#[derive(Debug, thiserror::Error)]
#[error("retry catalog lock acquisition")]
struct WaitFor(LockObject, ObjectLockMode);

/// Late locks must not block while the attempt holds earlier rows or objects.
pub(crate) fn lock_or_retry(
    tx: &dyn Edit, object: LockObject, mode: ObjectLockMode,
) -> error::Result<()> {
    match tx.lock(object, mode, true) {
        Err(e) if matches!(e.find::<error::transaction::Failure>(), Some(error::transaction::Failure::Conflict)) => {
            Err(WaitFor(object, mode).into())
        }
        other => other,
    }
}

/// Release the whole attempt before waiting, then release the temporary
/// wait lock before reselecting rows. Never retry a timeout or rollback error.
pub(crate) fn with_lock_retry<T>(
    tx: &impl SchemaChange, acquire: impl Fn() -> error::Result<T>,
) -> error::Result<T> {
    loop {
        let wait = match tx.with_savepoint(&acquire) {
            Ok(value) => return Ok(value),
            Err(e) => e.downcast::<WaitFor>()?,
        };
        let result = tx.with_savepoint::<()>(|| {
            tx.lock(wait.0, wait.1, false)?;
            Err(wait.into())
        });
        if let Err(e) = result {
            e.downcast::<WaitFor>()?;
        }
    }
}
