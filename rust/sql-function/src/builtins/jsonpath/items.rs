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

//! Items point into the input or into a shared method result. Traversal
//! never copies a subtree just to keep a parent cursor alive.
use super::*;
use std::{
    ops::{Deref, Range},
    rc::Rc,
};

#[derive(Clone)]
pub(super) enum Text<'d> {
    Input(&'d str),
    Computed(Rc<(String, Charge)>, Range<usize>),
}

impl From<String> for Text<'_> {
    fn from(s: String) -> Self {
        let len = s.len();
        Self::Computed(Rc::new((s, Charge::default())), 0..len)
    }
}

impl Text<'_> {
    fn slice(&self, range: Range<usize>) -> Self {
        match self {
            Self::Input(raw) => Self::Input(&raw[range]),
            Self::Computed(raw, parent) => Self::Computed(
                raw.clone(),
                parent.start + range.start..parent.start + range.end,
            ),
        }
    }
}

#[derive(Clone)]
pub(super) struct Item<'d> {
    pub(super) raw: Text<'d>,
    pub(super) datetime: Option<datetime::Value>,
    pub(super) id: u64,
}

impl<'d> Item<'d> {
    pub(super) fn input(raw: &'d str) -> Self {
        Self {
            raw: Text::Input(raw),
            datetime: None,
            id: 0,
        }
    }
    pub(super) fn child(&self, range: Range<usize>, id: u64) -> Self {
        Self {
            raw: self.raw.slice(range),
            datetime: None,
            id,
        }
    }
}

impl From<String> for Item<'_> {
    fn from(raw: String) -> Self {
        Self {
            raw: raw.into(),
            datetime: None,
            id: 0,
        }
    }
}

impl Deref for Item<'_> {
    type Target = str;
    fn deref(&self) -> &str {
        match &self.raw {
            Text::Input(raw) => raw,
            Text::Computed(raw, range) => &raw.0[range.clone()],
        }
    }
}

// A single account covers simultaneously live lists and traversal frames.
// Dropping a list or a pending continuation also releases its reservation
// on early return, cancellation or a suppressed structural error.
#[derive(Default)]
pub(super) struct Charge {
    account: Option<Rc<Cell<usize>>>,
    bytes: usize,
}

impl Charge {
    pub(super) fn reserve(
        account: &Rc<Cell<usize>>,
        control: &dyn ExecutionControl,
        bytes: usize,
    ) -> Result<Self> {
        let mut charge = Self::default();
        charge.grow(account, control, bytes)?;
        Ok(charge)
    }

    pub(super) fn add(&mut self, cx: &Context<'_>, bytes: usize) -> Result<()> {
        if bytes > cx.available() {
            cx.method_cache.evict();
        }
        self.grow(&cx.retained, cx.control, bytes)
    }

    fn grow(
        &mut self,
        account: &Rc<Cell<usize>>,
        control: &dyn ExecutionControl,
        bytes: usize,
    ) -> Result<()> {
        let total = account.get().saturating_add(bytes);
        if total > control.memory_budget_bytes() {
            return Err(report(
                SqlState::OUT_OF_MEMORY,
                "query memory limit exceeded",
            ));
        }
        self.account.get_or_insert_with(|| account.clone());
        account.set(total);
        self.bytes += bytes;
        Ok(())
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        if let Some(total) = &self.account {
            total.set(total.get() - self.bytes);
        }
    }
}

#[derive(Default)]
pub(super) struct Items<'d> {
    pub(super) values: Vec<Item<'d>>,
    pub(super) charge: Charge,
    pub(super) limit: Option<usize>,
    pub(super) materialize: bool,
}

impl Items<'_> {
    pub(super) fn full(&self) -> bool {
        self.limit.is_some_and(|limit| self.len() >= limit)
    }
}

impl<'d> Deref for Items<'d> {
    type Target = [Item<'d>];
    fn deref(&self) -> &[Item<'d>] {
        &self.values
    }
}

pub(super) struct Stack<T> {
    pub(super) values: Vec<T>,
    charge: Charge,
}

impl<T> Default for Stack<T> {
    fn default() -> Self {
        Self {
            values: Vec::new(),
            charge: Charge::default(),
        }
    }
}

impl<T> Stack<T> {
    pub(super) fn push(&mut self, cx: &Context<'_>, item: T) -> Result<()> {
        self.charge.reserve_slot(cx, &mut self.values)?;
        self.values.push(item);
        Ok(())
    }
}

impl Charge {
    fn reserve_slot<T>(&mut self, cx: &Context<'_>, values: &mut Vec<T>) -> Result<()> {
        if values.len() == values.capacity() {
            let more = values.len().max(1);
            self.add(cx, more.saturating_mul(size_of::<T>()))?;
            values.reserve_exact(more);
        }
        Ok(())
    }
}

impl<'d> Context<'d> {
    pub(super) fn push(&self, dest: &mut Items<'d>, item: impl Into<Item<'d>>) -> Result<()> {
        self.poll()?;
        if dest.full() {
            return Ok(());
        }
        let mut item = item.into();
        // Reserve list capacity and the bytes that can reach the output.
        dest.charge.reserve_slot(self, &mut dest.values)?;
        // Computed buffers can outlive the list that produced them. Keep
        // their reservation with the shared owner until the final view dies.
        let bytes = item.len();
        match &mut item.raw {
            Text::Computed(owner, _) if Rc::strong_count(owner) == 1 => {
                let (text, charge) = Rc::get_mut(owner).ok_or(Error::InvalidProgram)?;
                if charge.bytes == 0 {
                    charge.add(self, text.capacity())?;
                }
            }
            _ if dest.materialize => dest.charge.add(self, bytes)?,
            _ => (),
        }
        dest.values.push(item);
        Ok(())
    }
}

// Transfer a reservation to the finished value. No second, uncharged
// concatenation buffer is needed for a generated object.
impl Context<'_> {
    pub(super) fn available(&self) -> usize {
        self.control
            .memory_budget_bytes()
            .saturating_sub(self.retained.get())
    }

    pub(super) fn reserve(&self, bytes: usize) -> Result<Charge> {
        let mut charge = Charge::default();
        charge.add(self, bytes)?;
        Ok(charge)
    }

    pub(super) fn buffer(
        &self,
        len: usize,
        write: impl FnOnce(&mut String) -> Result<()>,
    ) -> Result<Item<'static>> {
        let charge = self.reserve(len)?;
        let mut text = String::with_capacity(len);
        write(&mut text)?;
        let range = 0..text.len();
        Ok(Item {
            raw: Text::Computed(Rc::new((text, charge)), range),
            datetime: None,
            id: 0,
        })
    }

    pub(super) fn join(&self, parts: &[&str]) -> Result<Item<'static>> {
        let len = parts.iter().fold(0usize, |n, p| n.saturating_add(p.len()));
        self.buffer(len, |text| {
            for &part in parts {
                let mut rest = part;
                while rest.len() > 8192 {
                    self.control.check()?;
                    let (chunk, tail) = rest.split_at(rest.floor_char_boundary(8192));
                    text.push_str(chunk);
                    rest = tail;
                }
                text.push_str(rest);
            }
            Ok(())
        })
    }
}
