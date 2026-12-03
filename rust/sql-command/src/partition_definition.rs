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

use sql_parser::{AlterPartitionSyntax, Node, PartitionElementSyntax, PartitionKind, PartitionSyntax, TableNameSyntax};

#[derive(Clone, Copy)]
pub enum CountError {
    MissingElements,
    Mismatch,
    Zero,
    Limit,
}

#[derive(Clone, Copy)]
pub enum SubpartitionLayout {
    None,
    ExplicitTemplate,
    InferredTemplate,
    Individual,
}

#[derive(Clone, Copy)]
pub(crate) struct SubpartitionPreparation {
    pub mark_two_levels: bool,
    pub use_template: Option<bool>,
    pub bind_individual: bool,
}

impl SubpartitionLayout {
    pub(crate) fn preparation(self) -> SubpartitionPreparation {
        let (mark_two_levels, use_template, bind_individual) = match self {
            Self::None => (false, None, false),
            Self::ExplicitTemplate => (false, Some(true), false),
            Self::InferredTemplate => (true, Some(true), false),
            Self::Individual => (false, Some(false), true),
        };
        SubpartitionPreparation { mark_two_levels, use_template, bind_individual }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SubpartitionFamily {
    Hash,
    Range,
    List,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AddedPartitionLayout {
    SingleLevel,
    ReuseTemplate { valid: bool },
    ExplicitChildren { template_valid: bool },
    DefaultChild { template_valid: bool, hash_count: Option<i64> },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AddedPartitionLayoutError {
    MissingElements,
    NotComposite,
    MixedChildren,
}

pub(crate) fn plan_added_partition_layout(
    mut explicit_children: impl Iterator<Item = bool>,
    single_level: bool,
    has_template: bool,
    template_valid: bool,
    hash_children: bool,
) -> Result<AddedPartitionLayout, AddedPartitionLayoutError> {
    use AddedPartitionLayout as Layout;
    use AddedPartitionLayoutError as Error;

    let first = explicit_children.next().ok_or(Error::MissingElements)?;
    if single_level {
        return if first || explicit_children.any(|explicit| explicit) {
            Err(Error::NotComposite)
        } else {
            Ok(Layout::SingleLevel)
        };
    }
    if explicit_children.any(|explicit| explicit != first) {
        return Err(Error::MixedChildren);
    }
    if first {
        Ok(Layout::ExplicitChildren { template_valid: template_valid && !has_template })
    } else if has_template {
        Ok(Layout::ReuseTemplate { valid: template_valid })
    } else {
        Ok(Layout::DefaultChild { template_valid, hash_count: hash_children.then_some(1) })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SubpartitionElementsPlan {
    Hash,
    Range,
    List,
    DefaultHash(i64),
    DefaultRange(i64),
    DefaultList,
    Skip,
    Invalid,
    UnexpectedValuesIn,
    RequiresValuesIn,
}

pub(crate) fn plan_subpartition_elements(
    family: Option<SubpartitionFamily>,
    first: Option<SubpartitionFamily>,
    hash_count: i64,
    key_width: i64,
    alter_add: bool,
) -> SubpartitionElementsPlan {
    use SubpartitionElementsPlan as Plan;
    use SubpartitionFamily::{Hash, List, Range};

    if alter_add {
        match (family, first) {
            (Some(Range), Some(List)) => return Plan::UnexpectedValuesIn,
            (Some(List), Some(Range)) => return Plan::RequiresValuesIn,
            (Some(Range | List), _) => (),
            _ => return Plan::Skip,
        }
    }

    match (family, first) {
        (Some(Range), None) => Plan::DefaultRange(key_width),
        (Some(List), None) => Plan::DefaultList,
        (_, None) if hash_count > 0 => Plan::DefaultHash(hash_count),
        (_, None) => Plan::Invalid,
        (None, _) => Plan::Skip,
        (Some(Hash), Some(Hash)) => Plan::Hash,
        (Some(Range), Some(Range)) => Plan::Range,
        (Some(List), Some(List)) => Plan::List,
        _ => Plan::Invalid,
    }
}

pub struct PartitionLevel<'a> {
    pub syntax: PartitionSyntax<'a>,
    pub count: Result<i64, CountError>,
    pub individual_hash_count: Option<i64>,
}

pub struct PartitionDefinition<'a> {
    pub primary: PartitionLevel<'a>,
    pub secondary: Option<PartitionLevel<'a>>,
    pub subpartition_layout: SubpartitionLayout,
    pub max_count: i64,
}

pub struct PartitionElement<'a> {
    pub syntax: PartitionElementSyntax<'a>,
    pub supported_engine: bool,
}

#[derive(Clone, Copy)]
pub struct PartitionElements<'a>(&'a [Node]);

impl<'a> PartitionElements<'a> {
    pub fn iter(self) -> impl Iterator<Item = PartitionElement<'a>> {
        self.0.iter().map(|node| {
            let syntax = node.partition_element().expect("partition grammar produces an element");
            let supported_engine = syntax.engine.is_none_or(|name| name.eq_ignore_ascii_case(b"innodb"));
            PartitionElement { syntax, supported_engine }
        })
    }
}

impl<'a> PartitionElement<'a> {
    pub fn subpartitions(&self) -> PartitionElements<'a> {
        PartitionElements(self.syntax.subpartitions)
    }
}

pub enum PartitionRemoval {
    Drop,
    DropSubpartition,
    Truncate,
    TruncateSubpartition,
}

pub(crate) struct RemovalCatalogFacts {
    pub partitioned: bool,
    pub composite: bool,
    pub parent_range_or_list: bool,
    pub child_range_or_list: bool,
    pub has_requested_partitions: bool,
    pub requested_count: i64,
    pub existing_count: i64,
}

pub(crate) enum RemovalNameSource {
    Requested,
    Existing,
}

pub(crate) struct LocalIndexPartitionContext {
    pub auxiliary: bool,
    pub table_ids_match: bool,
    pub partitioned: bool,
    pub composite: bool,
    pub has_parts: bool,
    pub parents: usize,
}

pub(crate) struct LocalIndexPartitionPair {
    pub child_layout_matches: bool,
    pub hash: bool,
    pub hash_index_matches: bool,
}

pub(crate) enum LocalIndexPartitionComparison {
    Equal,
    Different,
    CompareValues,
}

impl LocalIndexPartitionPair {
    pub(crate) fn comparison(self) -> LocalIndexPartitionComparison {
        use LocalIndexPartitionComparison::*;
        match (self.child_layout_matches, self.hash, self.hash_index_matches) {
            (false, _, _) | (true, true, false) => Different,
            (true, true, true) => Equal,
            (true, false, _) => CompareValues,
        }
    }
}

pub(crate) trait LocalIndexPartitionCatalog {
    type Error;

    fn child_count(&self, parent: usize) -> Result<usize, Self::Error>;
    fn select_parent(&mut self, parent: usize, child: Option<usize>) -> Result<LocalIndexPartitionPair, Self::Error>;
    fn select_child(&mut self) -> Result<LocalIndexPartitionPair, Self::Error>;
    fn values_match(&self, child: bool) -> Result<bool, Self::Error>;
    fn apply_name(&mut self, child: bool) -> Result<(), Self::Error>;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LocalIndexPartitionError<E> {
    InvalidArgument,
    MissingParts,
    Incompatible,
    Catalog(E),
}

pub(crate) fn map_local_index_partitions<C: LocalIndexPartitionCatalog>(
    catalog: &mut C, context: LocalIndexPartitionContext, subpartition: bool,
) -> Result<(), LocalIndexPartitionError<C::Error>> {
    use LocalIndexPartitionError as Error;

    if !context.auxiliary {
        return Ok(());
    }
    if !context.table_ids_match || (!subpartition && !context.partitioned) {
        return Err(Error::InvalidArgument);
    }
    if subpartition && !context.composite {
        return Ok(());
    }
    if !context.has_parts {
        return Err(Error::MissingParts);
    }
    let check = |catalog: &C, pair: LocalIndexPartitionPair, child| {
        let matched = match pair.comparison() {
            LocalIndexPartitionComparison::Equal => true,
            LocalIndexPartitionComparison::Different => false,
            LocalIndexPartitionComparison::CompareValues => catalog.values_match(child).map_err(Error::Catalog)?,
        };
        if matched { Ok(()) } else { Err(Error::Incompatible) }
    };
    for parent in 0..context.parents {
        if subpartition {
            for child in 0..catalog.child_count(parent).map_err(Error::Catalog)? {
                let pair = catalog.select_parent(parent, Some(child)).map_err(Error::Catalog)?;
                check(catalog, pair, false)?;
                let pair = catalog.select_child().map_err(Error::Catalog)?;
                check(catalog, pair, true)?;
                catalog.apply_name(true).map_err(Error::Catalog)?;
            }
        } else {
            let pair = catalog.select_parent(parent, None).map_err(Error::Catalog)?;
            check(catalog, pair, false)?;
            catalog.apply_name(false).map_err(Error::Catalog)?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SubpartitionRemoval {
    Drop,
    Truncate,
}

pub(crate) struct SubpartitionRemovalParent {
    pub id: i64,
    pub visible_children: usize,
    pub configured_children: i64,
}

pub(crate) trait SubpartitionRemovalCatalog {
    type Error;

    fn requested_name(&self, index: usize) -> Result<&[u8], Self::Error>;
    fn parent(&self, index: usize) -> Result<SubpartitionRemovalParent, Self::Error>;
    fn child_name(&self, parent: usize, child: usize) -> Result<&[u8], Self::Error>;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SubpartitionRoute {
    pub parent: usize,
    pub child: usize,
    pub group: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SubpartitionRouteError<E> {
    Read(E),
    Unknown,
    LastChild,
    OtherParent,
}

pub(crate) fn route_subpartition_removal<C: SubpartitionRemovalCatalog>(
    operation: SubpartitionRemoval,
    requests: usize,
    parents: usize,
    catalog: &C,
    equal: impl Fn(&[u8], &[u8]) -> bool,
) -> Result<Vec<SubpartitionRoute>, SubpartitionRouteError<C::Error>> {
    use std::collections::HashMap;
    use SubpartitionRouteError as Error;

    let search = |name: &[u8], candidates: std::ops::Range<usize>| {
        for index in candidates {
            let parent = catalog.parent(index).map_err(Error::Read)?;
            for child in 0..parent.visible_children {
                let other = catalog.child_name(index, child).map_err(Error::Read)?;
                if equal(name, other) {
                    return Ok(Some((index, child, parent)));
                }
            }
        }
        Ok(None)
    };

    let mut routes: Vec<SubpartitionRoute> = Vec::with_capacity(requests);
    let mut groups = HashMap::new();
    for index in 0..requests {
        let name = catalog.requested_name(index).map_err(Error::Read)?;
        let group = if operation == SubpartitionRemoval::Drop { routes.first() } else { None };
        let located = if let Some(first) = group {
            match search(name, first.parent..first.parent + 1)? {
                Some(located) => located,
                None if search(name, 0..parents)?.is_some() => return Err(Error::OtherParent),
                None => return Err(Error::Unknown),
            }
        } else {
            search(name, 0..parents)?.ok_or(Error::Unknown)?
        };
        let (parent, child, fact) = located;
        if operation == SubpartitionRemoval::Drop && index == 0 && fact.configured_children <= requests as i64 {
            return Err(Error::LastChild);
        }
        let next_group = groups.len();
        let group = *groups.entry(fact.id).or_insert(next_group);
        routes.push(SubpartitionRoute { parent, child, group });
    }
    Ok(routes)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CatalogRemovalError<E> {
    MissingRequest,
    NotPartitioned,
    RequiresRangeOrList,
    ForeignKey,
    LastPartition,
    UnknownPartition,
    Read(E),
}

pub(crate) fn validate_catalog_removal<'a, E>(
    operation: PartitionRemoval,
    facts: RemovalCatalogFacts,
    foreign_keys: impl Iterator<Item = (bool, bool)>,
    read_name: impl Fn(RemovalNameSource, i64) -> Result<&'a [u8], E>,
    equal: impl Fn(&[u8], &[u8]) -> bool,
) -> Result<(), CatalogRemovalError<E>> {
    use CatalogRemovalError as Error;
    use PartitionRemoval::*;
    let subpartition = matches!(operation, DropSubpartition | TruncateSubpartition);
    if !subpartition && !facts.has_requested_partitions {
        return Err(Error::MissingRequest);
    }
    let (partitioned, range_or_list) = if subpartition {
        (facts.composite, facts.child_range_or_list)
    } else {
        (facts.partitioned, facts.parent_range_or_list)
    };
    if !partitioned {
        return Err(Error::NotPartitioned);
    }
    if !range_or_list {
        return Err(Error::RequiresRangeOrList);
    }
    let mut referenced = false;
    let mut has_other_child = false;
    for (parent, child) in foreign_keys {
        referenced |= parent;
        has_other_child |= !child;
        if referenced && has_other_child {
            return Err(Error::ForeignKey);
        }
    }
    if subpartition {
        return Ok(());
    }
    if matches!(operation, Drop) && facts.requested_count >= facts.existing_count {
        return Err(Error::LastPartition);
    }
    visit_catalog_partition_targets(facts.requested_count, facts.existing_count, read_name, equal, |_| ())
}

pub(crate) fn visit_catalog_partition_targets<'a, E>(
    requests: i64,
    existing: i64,
    read_name: impl Fn(RemovalNameSource, i64) -> Result<&'a [u8], E>,
    equal: impl Fn(&[u8], &[u8]) -> bool,
    mut visit: impl FnMut(i64),
) -> Result<(), CatalogRemovalError<E>> {
    use CatalogRemovalError as Error;
    for requested in 0..requests {
        if existing <= 0 {
            return Err(Error::UnknownPartition);
        }
        let target = read_name(RemovalNameSource::Requested, requested).map_err(Error::Read)?;
        let mut matched = None;
        for slot in 0..existing {
            let name = read_name(RemovalNameSource::Existing, slot).map_err(Error::Read)?;
            if equal(name, target) {
                matched = Some(slot);
                break;
            }
        }
        visit(matched.ok_or(Error::UnknownPartition)?);
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) enum RemovalLayout {
    Unpartitioned,
    SingleLevel { hash: bool },
    Composite { parent_hash: bool, child_hash: bool },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RemovalError {
    Unpartitioned,
    NotComposite,
    HashPartition,
    HashSubpartition,
    MissingNames,
    Duplicate(usize),
}

pub(crate) fn validate_partition_removal<'a, T>(
    layout: RemovalLayout,
    subpartition: bool,
    names: &[T],
    name: impl Fn(&T) -> &'a [u8],
    equal: impl Fn(&[u8], &[u8]) -> bool,
) -> Result<(), RemovalError> {
    use RemovalError as Error;
    use RemovalLayout as Layout;

    match (layout, subpartition) {
        (Layout::Unpartitioned, _) => return Err(Error::Unpartitioned),
        (Layout::SingleLevel { .. }, true) => return Err(Error::NotComposite),
        (Layout::SingleLevel { hash: true } | Layout::Composite { parent_hash: true, .. }, false) => {
            return Err(Error::HashPartition);
        }
        (Layout::Composite { child_hash: true, .. }, true) => return Err(Error::HashSubpartition),
        _ => (),
    }
    if names.is_empty() {
        return Err(Error::MissingNames);
    }
    for (index, target) in names.iter().enumerate() {
        if names[..index].iter().any(|previous| equal(name(target), name(previous))) {
            return Err(Error::Duplicate(index));
        }
    }
    Ok(())
}

pub enum PartitionChange<'a> {
    Repartition(Option<PartitionDefinition<'a>>),
    Add(PartitionElements<'a>),
    AddSubpartition { parent: &'a [u8], elements: PartitionElements<'a> },
    Remove { names: Vec<&'a [u8]>, operation: PartitionRemoval },
    Exchange { name: &'a [u8], table: TableNameSyntax<'a> },
}

impl<'a> PartitionChange<'a> {
    pub(crate) fn bind(syntax: AlterPartitionSyntax<'a>, max_count: i64) -> Self {
        match syntax {
            AlterPartitionSyntax::Repartition(node) => Self::Repartition(PartitionDefinition::bind(node, max_count)),
            AlterPartitionSyntax::Add(elements) => Self::Add(PartitionElements(elements)),
            AlterPartitionSyntax::AddSubpartition { parent, elements } => {
                Self::AddSubpartition { parent, elements: PartitionElements(elements) }
            }
            AlterPartitionSyntax::Remove { names, subpartition, truncate } => {
                let operation = match (subpartition, truncate) {
                    (false, false) => PartitionRemoval::Drop,
                    (true, false) => PartitionRemoval::DropSubpartition,
                    (false, true) => PartitionRemoval::Truncate,
                    (true, true) => PartitionRemoval::TruncateSubpartition,
                };
                let names = names.iter().map(Node::as_text).collect();
                Self::Remove { names, operation }
            }
            AlterPartitionSyntax::Exchange { name, table } => Self::Exchange { name, table },
        }
    }
}

fn is_hash_like(kind: PartitionKind) -> bool {
    matches!(kind, PartitionKind::Hash | PartitionKind::Key)
}

impl<'a> PartitionLevel<'a> {
    pub fn elements(&self) -> PartitionElements<'a> {
        PartitionElements(self.syntax.elements)
    }

    fn bind(syntax: PartitionSyntax<'a>, limit: i64) -> Self {
        let explicit = syntax.elements.len() as i64;
        let specified = syntax.count.map(|count| count as i64);
        let hash = is_hash_like(syntax.kind);
        let count = if !hash && explicit == 0 {
            Err(CountError::MissingElements)
        } else if explicit != 0 && specified.is_some_and(|count| count != explicit) {
            Err(CountError::Mismatch)
        } else if hash {
            // Named partitions establish their physical count during schema construction.
            let count = specified.unwrap_or(1);
            if count <= 0 {
                Err(CountError::Zero)
            } else if count > limit {
                Err(CountError::Limit)
            } else {
                Ok(count)
            }
        } else {
            Ok(explicit)
        };
        let individual_hash_count = Some(specified.unwrap_or(1)).filter(|count| *count > 0);
        Self { syntax, count, individual_hash_count }
    }
}

impl<'a> PartitionDefinition<'a> {
    pub fn bind(node: &'a Node, max_count: i64) -> Option<Self> {
        let primary = node.partition()?;
        let secondary = primary.subpartition.and_then(Node::partition);
        let subpartition_layout = match &secondary {
            None => SubpartitionLayout::None,
            Some(secondary) if secondary.template => SubpartitionLayout::ExplicitTemplate,
            Some(secondary) if is_hash_like(secondary.kind)
                && !primary.elements.iter().any(Node::has_individual_subpartitions) =>
            {
                SubpartitionLayout::InferredTemplate
            }
            Some(_) => SubpartitionLayout::Individual,
        };
        Some(Self {
            primary: PartitionLevel::bind(primary, max_count),
            secondary: secondary.map(|syntax| PartitionLevel::bind(syntax, max_count)),
            subpartition_layout,
            max_count,
        })
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_index_mapping_rejects_mismatched_layouts_before_writing_names() {
        struct Catalog {
            child_layout_matches: bool,
            child_matches: bool,
            renamed: usize,
        }
        impl LocalIndexPartitionCatalog for Catalog {
            type Error = ();

            fn child_count(&self, _: usize) -> Result<usize, ()> { Ok(1) }
            fn select_parent(&mut self, _: usize, _: Option<usize>) -> Result<LocalIndexPartitionPair, ()> {
                Ok(LocalIndexPartitionPair {
                    child_layout_matches: self.child_layout_matches,
                    hash: true,
                    hash_index_matches: true,
                })
            }
            fn select_child(&mut self) -> Result<LocalIndexPartitionPair, ()> {
                Ok(LocalIndexPartitionPair { child_layout_matches: true, hash: false, hash_index_matches: false })
            }
            fn values_match(&self, _: bool) -> Result<bool, ()> { Ok(self.child_matches) }
            fn apply_name(&mut self, _: bool) -> Result<(), ()> {
                self.renamed += 1;
                Ok(())
            }
        }
        let context = || LocalIndexPartitionContext {
            auxiliary: true,
            table_ids_match: true,
            partitioned: true,
            composite: true,
            has_parts: true,
            parents: 1,
        };
        let mut catalog = Catalog { child_layout_matches: false, child_matches: true, renamed: 0 };
        assert_eq!(map_local_index_partitions(&mut catalog, context(), true), Err(LocalIndexPartitionError::Incompatible));
        assert_eq!(catalog.renamed, 0);
        catalog.child_layout_matches = true;
        catalog.child_matches = false;
        assert_eq!(map_local_index_partitions(&mut catalog, context(), true), Err(LocalIndexPartitionError::Incompatible));
        assert_eq!(catalog.renamed, 0);
        catalog.child_matches = true;
        assert_eq!(map_local_index_partitions(&mut catalog, context(), true), Ok(()));
        assert_eq!(catalog.renamed, 1);
    }

    #[test]
    fn partition_routes_match_first_catalog_slot_in_request_order() {
        use RemovalNameSource::{Existing, Requested};
        let catalog: [&[u8]; 4] = [b"p0", b"p1", b"P1", b"p3"];
        let requests: [&[u8]; 2] = [b"P3", b"P1"];
        let mut slots = Vec::new();
        visit_catalog_partition_targets(
            requests.len() as i64,
            catalog.len() as i64,
            |source, index| match source {
                Requested => Ok::<_, ()>(requests[index as usize]),
                Existing => Ok(catalog[index as usize]),
            },
            <[u8]>::eq_ignore_ascii_case,
            |slot| slots.push(slot),
        ).unwrap();
        assert_eq!(slots, vec![3, 1]);
    }

    #[test]
    fn subpartition_routes_keep_first_group_order_and_drop_diagnostic_priority() {
        use SubpartitionRemoval::{Drop, Truncate};
        use SubpartitionRouteError::{LastChild, OtherParent, Unknown};

        struct Catalog<'a>(&'a [&'a [u8]]);
        impl SubpartitionRemovalCatalog for Catalog<'_> {
            type Error = ();

            fn requested_name(&self, index: usize) -> Result<&[u8], ()> {
                Ok(self.0[index])
            }

            fn parent(&self, index: usize) -> Result<SubpartitionRemovalParent, ()> {
                Ok(SubpartitionRemovalParent {
                    id: 10 - index as i64,
                    visible_children: 2,
                    configured_children: if index == 1 { 2 } else { 3 },
                })
            }

            fn child_name(&self, parent: usize, child: usize) -> Result<&[u8], ()> {
                let names: [[&[u8]; 2]; 2] = [[b"pa", b"pb"], [b"qa", b"qb"]];
                Ok(names[parent][child])
            }
        }
        let route = |operation, names: &[&[u8]]| {
            route_subpartition_removal(operation, names.len(), 2, &Catalog(names), <[u8]>::eq_ignore_ascii_case)
        };
        assert_eq!(route(Drop, &[b"qa", b"absent"]), Err(LastChild));
        assert_eq!(route(Drop, &[b"pa", b"qa"]), Err(OtherParent));
        assert_eq!(route(Drop, &[b"pa", b"absent"]), Err(Unknown));
        assert_eq!(route(Drop, &[b"pa", b"pb"]), Ok(vec![
            SubpartitionRoute { parent: 0, child: 0, group: 0 },
            SubpartitionRoute { parent: 0, child: 1, group: 0 },
        ]));
        assert_eq!(route(Truncate, &[b"QA", b"pb", b"qb"]), Ok(vec![
            SubpartitionRoute { parent: 1, child: 0, group: 0 },
            SubpartitionRoute { parent: 0, child: 1, group: 1 },
            SubpartitionRoute { parent: 1, child: 1, group: 0 },
        ]));
    }

    #[test]
    fn catalog_removal_checks_references_and_counts_before_names() {
        use CatalogRemovalError as Error;
        use PartitionRemoval::{Drop, DropSubpartition, Truncate};
        use RemovalNameSource::{Existing, Requested};

        let check = |operation, keys: &[(bool, bool)], requests: &[&[u8]]| {
            validate_catalog_removal(
                operation,
                RemovalCatalogFacts {
                    partitioned: true,
                    composite: true,
                    parent_range_or_list: true,
                    child_range_or_list: true,
                    has_requested_partitions: true,
                    requested_count: requests.len() as i64,
                    existing_count: 2,
                },
                keys.iter().copied(),
                |source, index| match (source, index) {
                    (Requested, _) => Ok(requests[index as usize]),
                    (Existing, 0) => Ok(b"p0".as_slice()),
                    (Existing, 1) => Ok(b"p1".as_slice()),
                    _ => Err(()),
                },
                <[u8]>::eq_ignore_ascii_case,
            )
        };
        assert_eq!(check(Drop, &[(true, false)], &[b"p0", b"absent"]), Err(Error::ForeignKey));
        assert_eq!(check(Drop, &[(true, true), (false, false)], &[b"p0"]), Err(Error::ForeignKey));
        assert_eq!(check(Drop, &[(true, true)], &[b"p0", b"absent"]), Err(Error::LastPartition));
        assert_eq!(check(Truncate, &[(true, true)], &[b"p0", b"absent"]), Err(Error::UnknownPartition));
        assert_eq!(check(Truncate, &[], &[b"P0", b"p1"]), Ok(()));
        assert_eq!(check(DropSubpartition, &[], &[b"child"]), Ok(()));
    }

    #[test]
    fn removal_checks_layout_before_names_and_reports_first_duplicate() {
        use RemovalError as Error;
        use RemovalLayout as Layout;

        let repeated: [&[u8]; 4] = [b"p0", b"other", b"P0", b"OTHER"];
        let validate = |layout, subpartition, names: &[&[u8]]| {
            validate_partition_removal(layout, subpartition, names, |name| *name, <[u8]>::eq_ignore_ascii_case)
        };
        assert_eq!(validate(Layout::Unpartitioned, false, &[]), Err(Error::Unpartitioned));
        assert_eq!(validate(Layout::SingleLevel { hash: true }, true, &repeated), Err(Error::NotComposite));
        assert_eq!(validate(Layout::SingleLevel { hash: true }, false, &repeated), Err(Error::HashPartition));
        let composite = Layout::Composite { parent_hash: false, child_hash: true };
        assert_eq!(validate(composite, true, &repeated), Err(Error::HashSubpartition));
        assert_eq!(validate(composite, false, &[]), Err(Error::MissingNames));
        assert_eq!(validate(composite, false, &repeated[..2]), Ok(()));
        assert_eq!(validate(composite, false, &repeated), Err(Error::Duplicate(2)));
    }

    #[test]
    fn adding_partitions_binds_children_against_the_existing_layout() {
        use AddedPartitionLayout as Layout;
        use AddedPartitionLayoutError as Error;

        let plan = |children: [bool; 2], single_level, has_template, template_valid, hash_children| {
            plan_added_partition_layout(children.into_iter(), single_level, has_template, template_valid, hash_children)
        };
        assert_eq!(plan([false, false], true, false, false, false), Ok(Layout::SingleLevel));
        assert_eq!(plan([false, true], true, false, false, false), Err(Error::NotComposite));
        assert_eq!(plan([false, true], false, true, true, true), Err(Error::MixedChildren));
        assert_eq!(plan([true, false], false, true, true, true), Err(Error::MixedChildren));
        assert_eq!(plan([false, false], false, true, false, true), Ok(Layout::ReuseTemplate { valid: false }));
        assert_eq!(plan([false, false], false, true, true, true), Ok(Layout::ReuseTemplate { valid: true }));
        assert_eq!(
            plan([true, true], false, true, true, true),
            Ok(Layout::ExplicitChildren { template_valid: false }),
        );
        assert_eq!(
            plan([false, false], false, false, false, true),
            Ok(Layout::DefaultChild { template_valid: false, hash_count: Some(1) }),
        );
        assert_eq!(
            plan([false, false], false, false, false, false),
            Ok(Layout::DefaultChild { template_valid: false, hash_count: None }),
        );
    }

    #[test]
    fn individual_defaults_use_each_family_and_bound_width() {
        use SubpartitionElementsPlan as Plan;
        use SubpartitionFamily::*;
        assert_eq!(plan_subpartition_elements(Some(Hash), None, 3, 2, false), Plan::DefaultHash(3));
        assert_eq!(plan_subpartition_elements(Some(Hash), None, 0, 2, false), Plan::Invalid);
        assert_eq!(plan_subpartition_elements(Some(Range), None, 0, 2, false), Plan::DefaultRange(2));
        assert_eq!(plan_subpartition_elements(Some(List), None, 0, 2, false), Plan::DefaultList);
    }

    #[test]
    fn adding_a_subpartition_preserves_the_direction_of_value_diagnostics() {
        use SubpartitionElementsPlan as Plan;
        use SubpartitionFamily::*;
        assert_eq!(plan_subpartition_elements(Some(Range), Some(List), 0, 0, true), Plan::UnexpectedValuesIn);
        assert_eq!(plan_subpartition_elements(Some(List), Some(Range), 0, 0, true), Plan::RequiresValuesIn);
        assert_eq!(plan_subpartition_elements(Some(Range), Some(List), 0, 0, false), Plan::Invalid);
        assert_eq!(plan_subpartition_elements(Some(Hash), Some(Hash), 0, 0, true), Plan::Skip);
    }
}
