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


#[derive(Clone, Copy)]
pub(crate) struct Layout {
    pub stored_partitioned: bool,
    pub stored_composite: bool,
    pub partitioned: bool,
    pub composite: bool,
    pub hash_parents: bool,
    pub hash_children: bool,
    pub parents_present: bool,
    pub template_present: bool,
    pub parents: i64,
    pub configured_parents: i64,
    pub template_children: i64,
    pub configured_template_children: i64,
}

#[derive(Clone, Copy)]
pub(crate) enum Group {
    Parents,
    Template,
    Children(i64),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Error<E> {
    Storage(E),
    InvalidLayout,
    InvalidIndex,
    HashNameOverflow,
    TemplateNameOverflow,
}

pub(crate) trait Catalog {
    type Error;

    fn layout(&self) -> Layout;
    fn leaf_count(&self) -> Result<i64, Self::Error>;
    fn child_count(&self, parent: i64) -> Result<i64, Self::Error>;
    fn reserve(&mut self, group: Group, count: i64) -> Result<(), Self::Error>;
    fn add_named(&mut self, group: Group, template_index: i64, name: &[u8]) -> Result<(), Self::Error>;
    fn name(&self, group: Group, slot: i64) -> Result<&[u8], Self::Error>;
    fn index(&self, group: Group, slot: i64) -> Result<i64, Self::Error>;
    fn set_index(&mut self, group: Group, slot: i64, index: i64) -> Result<(), Self::Error>;
    fn mark_template_valid(&mut self);
}

pub(crate) fn format<C: Catalog>(
    catalog: &mut C, name_capacity: usize, template_only: bool,
) -> Result<bool, Error<C::Error>> {
    let mut buffer = Vec::new();
    if template_only {
        return materialize_template(catalog, &mut buffer, name_capacity);
    }

    let layout = catalog.layout();
    if layout.stored_partitioned && !layout.parents_present {
        if !layout.hash_parents || layout.configured_parents <= 0 {
            return Err(Error::InvalidLayout);
        }
        buffer.resize(name_capacity, 0);
        seed_hash_names(catalog, Group::Parents, layout.configured_parents, &mut buffer)?;
    }

    let layout = catalog.layout();
    if layout.stored_composite && layout.hash_children && catalog.leaf_count().map_err(Error::Storage)? <= 0 {
        if !layout.parents_present || layout.parents <= 0 || layout.configured_template_children <= 0 {
            return Err(Error::InvalidLayout);
        }
        if !layout.template_present {
            buffer.resize(name_capacity, 0);
            seed_hash_names(catalog, Group::Template, layout.configured_template_children, &mut buffer)?;
        }
    }
    let generated = materialize_template(catalog, &mut buffer, name_capacity)?;
    if generated {
        catalog.mark_template_valid();
    }
    initialize_indexes(catalog)?;
    Ok(generated)
}

fn seed_hash_names<C: Catalog>(
    catalog: &mut C, group: Group, count: i64, buffer: &mut [u8],
) -> Result<(), Error<C::Error>> {
    use crate::partition_names::{write_hash_name, HashNameError};

    catalog.reserve(group, count).map_err(Error::Storage)?;
    for slot in 0..count {
        let length = write_hash_name(slot, false, None, buffer).map_err(|error| match error {
            HashNameError::InvalidIndex => Error::InvalidLayout,
            HashNameError::BufferTooSmall => Error::HashNameOverflow,
        })?;
        catalog.add_named(group, 0, &buffer[..length]).map_err(Error::Storage)?;
    }
    Ok(())
}

fn materialize_template<C: Catalog>(
    catalog: &mut C, buffer: &mut Vec<u8>, name_capacity: usize,
) -> Result<bool, Error<C::Error>> {
    let layout = catalog.layout();
    if !layout.composite || catalog.leaf_count().map_err(Error::Storage)? > 0 {
        return Ok(false);
    }
    if !layout.parents_present || layout.parents <= 0 || !layout.template_present || layout.template_children <= 0 {
        return Err(Error::InvalidLayout);
    }
    buffer.resize(name_capacity, 0);
    for parent in 0..layout.parents {
        let group = Group::Children(parent);
        if catalog.child_count(parent).map_err(Error::Storage)? > 0 {
            return Err(Error::InvalidIndex);
        }
        catalog.reserve(group, layout.template_children).map_err(Error::Storage)?;
        for slot in 0..layout.template_children {
            let name = catalog.name(Group::Parents, parent).map_err(Error::Storage)?;
            let template = catalog.name(Group::Template, slot).map_err(Error::Storage)?;
            let length = write_template_name(name, template, buffer).ok_or(Error::TemplateNameOverflow)?;
            catalog.add_named(group, slot, &buffer[..length]).map_err(Error::Storage)?;
        }
    }
    Ok(true)
}

fn write_template_name(parent: &[u8], template: &[u8], buffer: &mut [u8]) -> Option<usize> {
    let parent = parent.split(|byte| *byte == 0).next().unwrap_or_default();
    let template = template.split(|byte| *byte == 0).next().unwrap_or_default();
    let mid = parent.len() + 1;
    let length = mid + template.len();
    if length >= buffer.len() {
        return None;
    }
    buffer[..parent.len()].copy_from_slice(parent);
    buffer[parent.len()] = b's';
    buffer[mid..length].copy_from_slice(template);
    buffer[length] = 0;
    Some(length)
}

fn initialize_indexes<C: Catalog>(catalog: &mut C) -> Result<(), Error<C::Error>> {
    let layout = catalog.layout();
    if !layout.partitioned {
        return Ok(());
    }
    let mut parent_indexes_present = false;
    for parent in 0..layout.parents {
        initialize_index(catalog, Group::Parents, parent, &mut parent_indexes_present)?;
        if layout.composite {
            let group = Group::Children(parent);
            let count = catalog.child_count(parent).map_err(Error::Storage)?;
            let mut child_indexes_present = false;
            for child in 0..count {
                initialize_index(catalog, group, child, &mut child_indexes_present)?;
            }
        }
    }
    Ok(())
}

fn initialize_index<C: Catalog>(
    catalog: &mut C, group: Group, slot: i64, present: &mut bool,
) -> Result<(), Error<C::Error>> {
    let index = catalog.index(group, slot).map_err(Error::Storage)?;
    if slot == 0 {
        *present = index >= 0;
    } else {
        // Existing child layouts can contain a zero after an unset first index.
        let supplied = if matches!(group, Group::Children(_)) && !*present { index > 0 } else { index >= 0 };
        if supplied != *present {
            return Err(Error::InvalidIndex);
        }
    }
    if !*present {
        catalog.set_index(group, slot, slot).map_err(Error::Storage)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_names_keep_catalog_bytes_and_reserve_the_terminator() {
        let mut buffer = [0; 12];
        let length = write_template_name("区域".as_bytes(), b"p0\0rest", &mut buffer).unwrap();
        assert_eq!(&buffer[..length], "区域sp0".as_bytes());
        assert_eq!(buffer[length], 0);
        assert_eq!(write_template_name(b"p", b"x", &mut [0; 3]), None);
    }

    #[test]
    fn unset_child_indexes_accept_zero_but_unset_parent_indexes_do_not() {
        struct Entries([i64; 2]);
        impl Catalog for Entries {
            type Error = ();

            fn layout(&self) -> Layout { unreachable!() }
            fn leaf_count(&self) -> Result<i64, ()> { unreachable!() }
            fn child_count(&self, _: i64) -> Result<i64, ()> { unreachable!() }
            fn reserve(&mut self, _: Group, _: i64) -> Result<(), ()> { unreachable!() }
            fn add_named(&mut self, _: Group, _: i64, _: &[u8]) -> Result<(), ()> { unreachable!() }
            fn name(&self, _: Group, _: i64) -> Result<&[u8], ()> { unreachable!() }
            fn index(&self, _: Group, slot: i64) -> Result<i64, ()> { Ok(self.0[slot as usize]) }
            fn set_index(&mut self, _: Group, slot: i64, index: i64) -> Result<(), ()> {
                self.0[slot as usize] = index;
                Ok(())
            }
            fn mark_template_valid(&mut self) { unreachable!() }
        }
        let mut present = false;
        let mut children = Entries([-1, 0]);
        assert_eq!(initialize_index(&mut children, Group::Children(0), 0, &mut present), Ok(()));
        assert_eq!(initialize_index(&mut children, Group::Children(0), 1, &mut present), Ok(()));
        assert_eq!(children.0, [0, 1]);
        let mut parents = Entries([-1, 0]);
        assert_eq!(initialize_index(&mut parents, Group::Parents, 0, &mut present), Ok(()));
        assert_eq!(initialize_index(&mut parents, Group::Parents, 1, &mut present), Err(Error::InvalidIndex));
    }
}
