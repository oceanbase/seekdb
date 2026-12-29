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

use crate::{ExclusiveFile, Transfer};
use std::fs::File;
use std::io;
use std::mem::MaybeUninit;
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::sync::OnceLock;

/// A locked data file with independent buffered read handles on Linux.
/// Writes, durability operations and direct I/O use the original descriptor.
pub struct PositionedFile {
    // Drop the optional handles before releasing the exclusive claim.
    #[cfg(target_os = "linux")]
    readers: [OnceLock<Option<File>>; 15],
    #[cfg(target_os = "linux")]
    first_reader: OnceLock<usize>,
    owner: Arc<ExclusiveFile>,
    direct_io: bool,
}

impl PositionedFile {
    pub fn new(file: ExclusiveFile, direct_io: bool) -> Self {
        Self {
            #[cfg(target_os = "linux")]
            readers: Default::default(),
            #[cfg(target_os = "linux")]
            first_reader: OnceLock::new(),
            owner: Arc::new(file),
            direct_io,
        }
    }

    pub fn owner(&self) -> &Arc<ExclusiveFile> {
        &self.owner
    }

    pub fn as_file(&self) -> &File {
        self.owner.as_file()
    }

    pub fn direct_io(&self) -> bool {
        self.direct_io
    }

    pub fn read_up_to_at(&self, bytes: &mut [u8], offset: u64) -> Transfer {
        let file = self.as_file();
        #[cfg(target_os = "linux")]
        let file = if self.direct_io || bytes.is_empty() {
            file
        } else {
            self.buffered_reader().unwrap_or(file)
        };
        read_up_to_at(file, bytes, offset)
    }

    #[cfg(target_os = "linux")]
    fn buffered_reader(&self) -> Option<&File> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Keep only a number in TLS. The first reader uses the original file,
        // and thread churn cannot grow the set of open descriptors.
        thread_local! {
            static READER: usize = {
                static NEXT: AtomicUsize = AtomicUsize::new(0);
                NEXT.fetch_add(1, Ordering::Relaxed)
            };
        }
        let id = READER.with(|id| *id);
        let first = *self.first_reader.get_or_init(|| id);
        let slot = id.wrapping_sub(first) % (self.readers.len() + 1);
        let reader = self.readers.get(slot.checked_sub(1)?)?;
        reader.get_or_init(|| self.reopen().ok()).as_ref()
    }

    #[cfg(target_os = "linux")]
    fn reopen(&self) -> io::Result<File> {
        use std::os::fd::AsRawFd;

        // dup would still contend on the same open file description. Reopen
        // the pinned inode even if the original pathname has been replaced.
        let file = self.as_file();
        let reader = File::open(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
        if crate::FileIdentity::of(&reader)? != crate::FileIdentity::of(file)? {
            return Err(io::Error::other("reopened data file identity changed"));
        }
        Ok(reader)
    }
}

fn check_range(offset: u64, length: usize) -> io::Result<()> {
    if length != 0
        && offset
            .checked_add(length as u64)
            .is_none_or(|end| end > i64::MAX as u64)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "file range exceeds signed offsets",
        ));
    }
    Ok(())
}

/// Ask the OS to populate its page cache. A successful hint does not guarantee
/// residency and never replaces the caller's checked read.
pub fn prefetch_at(file: &File, offset: u64, length: u64) -> bool {
    // A zero length would advise through EOF on Linux.
    if length == 0 || offset.checked_add(length).is_none_or(|end| end > i64::MAX as u64) {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        if offset + length > libc::off_t::MAX as u64 {
            return false;
        }
        // SAFETY: the descriptor remains open and both signed offsets fit.
        unsafe {
            libc::posix_fadvise(file.as_raw_fd(), offset as _, length as _, libc::POSIX_FADV_WILLNEED) == 0
        }
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        let Ok(ra_count) = libc::c_int::try_from(length) else { return false };
        let advice = libc::radvisory { ra_offset: offset as _, ra_count };
        // SAFETY: F_RDADVISE consumes a radvisory during this call only.
        unsafe { libc::fcntl(file.as_raw_fd(), libc::F_RDADVISE, &advice) == 0 }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = file;
        false
    }
}

/// On Windows, this advances the shared file cursor as `FileExt::seek_read` does.
pub fn read_at(file: &File, bytes: &mut [u8], offset: u64) -> io::Result<usize> {
    check_range(offset, bytes.len())?;
    if bytes.is_empty() {
        return Ok(0);
    }
    loop {
        #[cfg(unix)]
        let result = {
            use std::os::unix::fs::FileExt;
            file.read_at(bytes, offset)
        };
        #[cfg(windows)]
        let result = {
            use std::os::windows::fs::FileExt;
            let count = bytes.len().min(u32::MAX as usize);
            file.seek_read(&mut bytes[..count], offset)
        };
        match result {
            #[cfg(windows)]
            Err(error)
                if error.raw_os_error()
                    == Some(windows_sys::Win32::Foundation::ERROR_HANDLE_EOF as i32) =>
            {
                return Ok(0)
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
            result => return result,
        }
    }
}

#[cfg(unix)]
pub fn read_uninit_at(
    file: &File,
    bytes: &mut [MaybeUninit<u8>],
    offset: u64,
) -> io::Result<usize> {
    check_range(offset, bytes.len())?;
    if bytes.is_empty() {
        return Ok(0);
    }
    loop {
        // SAFETY: the operating system writes at most bytes.len() bytes into the valid allocation.
        let result = unsafe {
            libc::pread(
                std::os::fd::AsRawFd::as_raw_fd(file),
                bytes.as_mut_ptr().cast(),
                bytes.len(),
                offset as libc::off_t,
            )
        };
        if result >= 0 {
            return Ok(result as usize);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(windows)]
pub fn read_uninit_at(
    file: &File,
    bytes: &mut [MaybeUninit<u8>],
    offset: u64,
) -> io::Result<usize> {
    for byte in bytes.iter_mut() {
        byte.write(0);
    }
    // SAFETY: every element was initialized immediately above.
    let bytes = unsafe {
        std::slice::from_raw_parts_mut(bytes.as_mut_ptr().cast::<u8>(), bytes.len())
    };
    read_at(file, bytes, offset)
}

/// On Windows, this advances the shared file cursor as `FileExt::seek_write` does.
pub fn write_at(file: &File, bytes: &[u8], offset: u64) -> io::Result<usize> {
    check_range(offset, bytes.len())?;
    if bytes.is_empty() {
        return Ok(0);
    }
    loop {
        #[cfg(unix)]
        let result = {
            use std::os::unix::fs::FileExt;
            file.write_at(bytes, offset)
        };
        #[cfg(windows)]
        let result = {
            use std::os::windows::fs::FileExt;
            let count = bytes.len().min(u32::MAX as usize);
            file.seek_write(&bytes[..count], offset)
        };
        match result {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
            result => return result,
        }
    }
}

/// Reads until the buffer is filled or EOF is reached. EOF is a successful short read.
pub fn read_up_to_at(file: &File, bytes: &mut [u8], offset: u64) -> Transfer {
    let mut transferred = 0;
    let result = (|| {
        check_range(offset, bytes.len())?;
        while transferred < bytes.len() {
            let count = read_at(file, &mut bytes[transferred..], offset + transferred as u64)?;
            if count == 0 {
                break;
            }
            transferred += count;
        }
        Ok(())
    })();
    Transfer {
        bytes: transferred,
        result,
    }
}

pub fn write_fully_at(file: &File, bytes: &[u8], offset: u64) -> Transfer {
    let mut transferred = 0;
    let result = (|| {
        check_range(offset, bytes.len())?;
        while transferred < bytes.len() {
            let count = write_at(file, &bytes[transferred..], offset + transferred as u64)?;
            if count == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            transferred += count;
        }
        Ok(())
    })();
    Transfer {
        bytes: transferred,
        result,
    }
}

pub fn read_exact_at(file: &File, bytes: &mut [u8], offset: u64) -> io::Result<()> {
    let transfer = read_up_to_at(file, bytes, offset);
    transfer.result?;
    if transfer.bytes != bytes.len() {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

pub fn write_all_at(file: &File, bytes: &[u8], offset: u64) -> io::Result<()> {
    write_fully_at(file, bytes, offset).result
}

/// Writes all bytes and ensures data and data-retrieval metadata durability.
/// The file must have been opened with a synchronous write mode, for example
/// [`crate::open_data_synchronous_read_write_prefer_direct`].
pub fn write_all_data_synchronous_at(file: &File, bytes: &[u8], offset: u64) -> io::Result<()> {
    write_all_at(file, bytes, offset)?;
    #[cfg(target_os = "emscripten")]
    if !bytes.is_empty() {
        // WasmFS strips synchronous open flags.
        file.sync_data()?;
    }
    Ok(())
}
