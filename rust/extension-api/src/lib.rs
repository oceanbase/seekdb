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

//! Synchronous, versioned Rust package boundary. All memory is borrowed for
//! one call. Only the originator dereferences its own context pointer.
use std::{
    ffi::c_void,
    io::{self, Read, Write},
    panic::{AssertUnwindSafe, catch_unwind},
};

pub const BACKUP: u32 = 1;
pub const WASM: u32 = 2;
pub const RPC: u32 = 3;
pub const REPLICATION: u32 = 4;
pub const READ: u32 = u32::MAX;
pub const WRITE: u32 = u32::MAX - 1;
pub const CHUNK: usize = 256 * 1024;

#[repr(C)]
pub struct Descriptor {
    pub major: u32,
    pub minor: u32,
    pub size: u32,
    pub kind: u32,
    pub required_features: u64,
    pub entry: Option<Entry>,
}
pub type Entry = unsafe extern "C" fn(*mut c_void, *mut Frame) -> i32;
#[repr(C)]
pub struct Frame {
    op: u32,
    input: *const u8,
    input_len: u64,
    output: *mut u8,
    output_len: u64,
    peer: Option<Entry>,
    context: *mut c_void,
    value: u64,
    diagnostic: [u8; 512],
}

#[derive(Clone, Copy)]
pub struct Provider(Entry);
impl Provider {
    /// # Safety
    /// The trusted package and its validated entry must stay mapped for process life.
    pub unsafe fn new(entry: Entry) -> Self {
        Self(entry)
    }
    pub fn call(&self, op: u32, input: &[u8], callback: impl Handler) -> io::Result<u64> {
        Remote {
            entry: Some(self.0),
            context: std::ptr::null_mut(),
            _scope: Default::default(),
        }
        .call(op, input, callback)
    }
    pub fn request(&self, op: u32, input: &[u8]) -> io::Result<u64> {
        self.call(op, input, reject)
    }
}

pub trait Handler: FnMut(u32, &[u8], &mut [u8], &mut Remote<'_>) -> io::Result<u64> {}
impl<F: FnMut(u32, &[u8], &mut [u8], &mut Remote<'_>) -> io::Result<u64>> Handler for F {}
pub fn reject(_: u32, _: &[u8], _: &mut [u8], _: &mut Remote<'_>) -> io::Result<u64> {
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "ungranted extension operation",
    ))
}
pub fn channel(stream: &mut (impl Read + Write)) -> impl Handler {
    move |op: u32, b: &[u8], out: &mut [u8], _: &mut Remote<'_>| match op {
        READ => Ok(stream.read(out)? as u64),
        WRITE => {
            stream.write_all(b)?;
            Ok(b.len() as u64)
        }
        _ => Err(io::Error::other("invalid stream operation")),
    }
}

pub struct Remote<'a> {
    entry: Option<Entry>,
    context: *mut c_void,
    _scope: std::marker::PhantomData<&'a mut ()>,
}
impl Remote<'_> {
    pub fn call<F: Handler>(&mut self, op: u32, input: &[u8], mut callback: F) -> io::Result<u64> {
        unsafe extern "C" fn invoke<F: Handler>(ctx: *mut c_void, frame: *mut Frame) -> i32 {
            // SAFETY: only exchange below supplies this temporary pointer.
            unsafe { dispatch(frame, &mut *ctx.cast::<F>()) }
        }
        self.exchange(
            op,
            input,
            &mut [],
            Some(invoke::<F>),
            std::ptr::from_mut(&mut callback).cast(),
        )
    }
    fn exchange(
        &mut self,
        op: u32,
        b: &[u8],
        out: &mut [u8],
        peer: Option<Entry>,
        context: *mut c_void,
    ) -> io::Result<u64> {
        let entry = self
            .entry
            .ok_or_else(|| io::Error::other("no extension peer"))?;
        let mut frame = Frame {
            op,
            input: b.as_ptr(),
            input_len: b.len() as u64,
            output: out.as_mut_ptr(),
            output_len: out.len() as u64,
            peer,
            context,
            value: 0,
            diagnostic: [0; 512],
        };
        // SAFETY: frame and buffers remain exclusive to this synchronous call.
        if unsafe { entry(self.context, &mut frame) } == 0 {
            Ok(frame.value)
        } else {
            let end = frame.diagnostic.iter().position(|x| *x == 0).unwrap_or(512);
            Err(io::Error::other(
                String::from_utf8_lossy(&frame.diagnostic[..end]).into_owned(),
            ))
        }
    }
}
impl Read for Remote<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let len = out.len().min(CHUNK);
        let n = self.exchange(READ, &[], &mut out[..len], None, std::ptr::null_mut())?;
        if n > len as u64 {
            return Err(io::Error::other("invalid read length"));
        }
        Ok(n as usize)
    }
}
impl Write for Remote<'_> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let b = &b[..b.len().min(CHUNK)];
        let n = self.exchange(WRITE, b, &mut [], None, std::ptr::null_mut())?;
        if n > b.len() as u64 {
            return Err(io::Error::other("invalid write length"));
        }
        Ok(n as usize)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// # Safety
/// The caller must use a live V1 frame with disjoint buffers, valid lengths
/// and callback context for this invocation only.
pub unsafe fn dispatch(frame: *mut Frame, mut run: impl Handler) -> i32 {
    let f = unsafe { &mut *frame };
    let mut remote = Remote {
        entry: f.peer,
        context: f.context,
        _scope: Default::default(),
    };
    let result = catch_unwind(AssertUnwindSafe(|| {
        if f.input_len > 16 << 20 || f.output_len > CHUNK as u64 {
            return Err(io::Error::other("invalid frame size"));
        }
        let b = unsafe { std::slice::from_raw_parts(f.input, f.input_len as usize) };
        let out = unsafe { std::slice::from_raw_parts_mut(f.output, f.output_len as usize) };
        run(f.op, b, out, &mut remote)
    }))
    .unwrap_or_else(|_| Err(io::Error::other("extension panic")));
    match result {
        Ok(n) => {
            f.value = n;
            0
        }
        Err(e) => {
            let msg = e.to_string();
            let n = msg.len().min(f.diagnostic.len());
            f.diagnostic[..n].copy_from_slice(&msg.as_bytes()[..n]);
            1
        }
    }
}

#[macro_export]
macro_rules! package {
    ($kind:expr,$run:path) => {
        unsafe extern "C" fn invoke(_: *mut std::ffi::c_void, frame: *mut $crate::Frame) -> i32 {
            unsafe { $crate::dispatch(frame, $run) }
        }
        #[unsafe(no_mangle)]
        pub static PACKAGE_V1: $crate::Descriptor = $crate::Descriptor {
            major: 1,
            minor: 0,
            size: std::mem::size_of::<$crate::Descriptor>() as u32,
            kind: $kind,
            required_features: 0,
            entry: Some(invoke),
        };
    };
}
