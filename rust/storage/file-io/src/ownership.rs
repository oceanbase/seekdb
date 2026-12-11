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

use std::fs::File;
use std::io;

#[cfg(test)]
mod tests;

/// Owns an exclusive file claim. On Emscripten the claim covers this module's
/// threads; admission between separate persistent instances remains external.
pub struct ExclusiveFile {
    // Fields drop in declaration order, keeping the claim through descriptor close.
    file: Option<File>,
    #[cfg(all(unix, not(target_os = "emscripten")))]
    owner_pid: u32,
    #[cfg(target_os = "emscripten")]
    _claim: platform::Claim,
}

impl ExclusiveFile {
    pub fn try_new(file: File) -> io::Result<Self> {
        Self::try_new_retaining(file).map_err(|(error, _file)| error)
    }

    /// Returns the file on failed admission so its creator can check close and cleanup.
    pub fn try_new_retaining(file: File) -> Result<Self, (io::Error, File)> {
        #[cfg(not(target_os = "emscripten"))]
        if let Err(error) = file.try_lock() {
            return Err((error.into(), file));
        }
        #[cfg(target_os = "emscripten")]
        let claim = match platform::Claim::acquire(&file) {
            Ok(claim) => claim,
            Err(error) => return Err((error, file)),
        };
        Ok(Self {
            file: Some(file),
            #[cfg(all(unix, not(target_os = "emscripten")))]
            owner_pid: std::process::id(),
            #[cfg(target_os = "emscripten")]
            _claim: claim,
        })
    }

    pub fn close(mut self) -> io::Result<()> {
        let file = self.file.take().unwrap();
        #[cfg(all(unix, not(target_os = "emscripten")))]
        let unlock = self.release_claim(&file);
        let closed = close_file(file);
        #[cfg(all(unix, not(target_os = "emscripten")))]
        unlock?;
        closed
    }

    #[cfg(all(unix, not(target_os = "emscripten")))]
    fn release_claim(&self, file: &File) -> io::Result<()> {
        // Fork duplicates the open file description. Only the acquiring
        // process may explicitly release its shared advisory lock.
        if self.owner_pid == std::process::id() {
            file.unlock()
        } else {
            Ok(())
        }
    }

    /// Borrows the descriptor for I/O. Callers must not unlock it or duplicate it
    /// into an owner that can outlive this exclusive claim.
    pub fn as_file(&self) -> &File {
        self.file.as_ref().unwrap()
    }
}

impl Drop for ExclusiveFile {
    fn drop(&mut self) {
        // A child between fork and exec can still hold the same open file
        // description. Explicit unlock releases the parent's claim immediately.
        #[cfg(all(unix, not(target_os = "emscripten")))]
        if let Some(file) = &self.file {
            let _ = self.release_claim(file);
        }
    }
}

#[cfg(target_os = "emscripten")]
mod platform {
    use super::*;
    use crate::FileIdentity;
    use std::collections::HashSet;
    use std::sync::{LazyLock, Mutex};

    static CLAIMS: LazyLock<Mutex<HashSet<FileIdentity>>> =
        LazyLock::new(|| Mutex::new(HashSet::new()));

    pub(super) struct Claim(FileIdentity);

    impl Claim {
        pub(super) fn acquire(file: &File) -> io::Result<Self> {
            let identity = FileIdentity::of(file)?;
            let mut claims = CLAIMS
                .lock()
                .map_err(|_| io::Error::other("exclusive file registry poisoned"))?;
            if !claims.insert(identity) {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            Ok(Self(identity))
        }
    }

    impl Drop for Claim {
        fn drop(&mut self) {
            CLAIMS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&self.0);
        }
    }
}

/// Consumes a file and attempts close once, including on an interrupted close.
pub fn close_file(file: File) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::fd::IntoRawFd;
        if unsafe { libc::close(file.into_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::IntoRawHandle;
        if unsafe { windows_sys::Win32::Foundation::CloseHandle(file.into_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}
