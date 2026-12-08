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

use sql_parser::{ForeignKeySyntax, ReferenceAction, ReferenceEvent, TableNameSyntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NameReservation {
    Published,
    Previous,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NameBindingError<E> {
    Empty,
    Duplicate,
    Catalog(E),
}

pub(crate) trait NameCatalog {
    type Error;

    fn timestamp(&mut self) -> i64;
    fn publish_and_reserve(
        &mut self,
        candidate: &[u8],
        reservation: NameReservation,
    ) -> Result<bool, Self::Error>;
}

pub(crate) fn bind_name<C: NameCatalog>(
    catalog: &mut C,
    explicit: Option<&[u8]>,
    table: &[u8],
    stem_limit: usize,
) -> Result<(), NameBindingError<C::Error>> {
    if let Some(name) = explicit {
        if name.is_empty() {
            return Err(NameBindingError::Empty);
        }
        let occupied = catalog
            .publish_and_reserve(name, NameReservation::Published)
            .map_err(NameBindingError::Catalog)?;
        return if occupied {
            Err(NameBindingError::Duplicate)
        } else {
            Ok(())
        };
    }

    let stem = &table[..table.len().min(stem_limit)];
    let stem = stem.split(|byte| *byte == 0).next().unwrap_or_default();
    let mut candidate = stem.to_vec();
    candidate.extend_from_slice(b"_OBFK_");
    let timestamp_start = candidate.len();
    loop {
        candidate.truncate(timestamp_start);
        candidate.extend_from_slice(catalog.timestamp().to_string().as_bytes());
        // Generated names reserve the previously published name, including
        // the empty slot on the first attempt.
        let occupied = catalog
            .publish_and_reserve(&candidate, NameReservation::Previous)
            .map_err(NameBindingError::Catalog)?;
        if !occupied {
            return Ok(());
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CatalogOperation {
    Create,
    AlterAdd,
    AlterState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CatalogReference {
    Copy,
    Primary,
    Index,
    Invalid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CatalogParentLookup {
    SelfReference,
    StoredId,
    EffectiveName,
}

pub(crate) struct CatalogParent {
    pub temporary: bool,
    pub has_session: bool,
    pub recycled: bool,
    pub same_table_id: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CatalogTarget {
    Parent,
    TrackParent,
    Mock,
    ModifyState,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CatalogAdmissionError<E> {
    Service(E),
    Unexpected,
    DuplicateName,
    MissingParent,
    HiddenParent,
    RecycledParent,
}

pub(crate) trait CatalogAdmission {
    type Error;

    fn name_exists(&mut self) -> Result<bool, Self::Error>;
    fn bind_reference(&mut self, reference: CatalogReference) -> Result<(), Self::Error>;
    fn lookup_parent(
        &mut self,
        lookup: CatalogParentLookup,
    ) -> Result<Option<CatalogParent>, Self::Error>;
}

pub(crate) struct CatalogRequest {
    pub operation: CatalogOperation,
    pub self_reference: bool,
    pub mock: bool,
    pub empty_name: bool,
    pub reference: CatalogReference,
    pub inner: bool,
    pub child_has_session: bool,
}

pub(crate) fn admit_catalog_foreign_key<C: CatalogAdmission>(
    catalog: &mut C,
    request: CatalogRequest,
) -> Result<CatalogTarget, CatalogAdmissionError<C::Error>> {
    use CatalogAdmissionError::*;
    use CatalogOperation::*;
    use CatalogParentLookup::*;

    if request.empty_name {
        return Err(Unexpected);
    }
    let name_exists = catalog.name_exists().map_err(Service)?;
    if request.operation == AlterState {
        if name_exists && !catalog.name_exists().map_err(Service)? {
            return Err(Unexpected);
        }
        return Ok(CatalogTarget::ModifyState);
    }
    if name_exists {
        return Err(DuplicateName);
    }

    let create = request.operation == Create;
    if create {
        let reference = if request.self_reference { request.reference } else { CatalogReference::Copy };
        if reference == CatalogReference::Invalid {
            return Err(Unexpected);
        }
        catalog.bind_reference(reference).map_err(Service)?;
        if request.mock && !request.self_reference {
            return Ok(CatalogTarget::Mock);
        }
    }
    let lookup = if request.self_reference {
        SelfReference
    } else if create {
        StoredId
    } else {
        EffectiveName
    };
    let parent = catalog.lookup_parent(lookup).map_err(Service)?;
    if request.mock {
        if !create && parent.is_some() {
            return Err(Unexpected);
        }
        return Ok(CatalogTarget::Mock);
    }

    let parent = parent.ok_or(MissingParent)?;
    if create && !parent.temporary && parent.has_session && request.child_has_session {
        return Err(HiddenParent);
    }
    if parent.recycled && !(create && request.inner) {
        return Err(RecycledParent);
    }
    Ok(if !create && !parent.same_table_id {
        CatalogTarget::TrackParent
    } else {
        CatalogTarget::Parent
    })
}

pub(crate) struct DropKey<'a> {
    pub name: &'a [u8],
    pub child: u64,
    pub column_count: usize,
    pub mock: bool,
}

pub(crate) trait DropCatalog {
    fn key(&self, slot: usize) -> DropKey<'_>;
    fn child_column(&self, key: usize, slot: usize) -> u64;
    fn drop_action(&self, slot: usize) -> Option<&[u8]>;
    fn names_equal(&self, left: &[u8], right: &[u8]) -> bool;
}

pub(crate) fn select_drop_key(
    catalog: &impl DropCatalog,
    table: u64,
    requested: &[u8],
    key_count: usize,
) -> Option<(usize, bool)> {
    (0..key_count).find_map(|slot| {
        let key = catalog.key(slot);
        (catalog.names_equal(requested, key.name) && key.child == table)
            .then_some((slot, key.mock))
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DropColumnError {
    InvalidAction,
    RetainedForeignKey(u64),
}

pub(crate) fn admit_drop_columns(
    catalog: &impl DropCatalog,
    table: u64,
    columns: impl IntoIterator<Item = u64>,
    key_count: usize,
    action_count: usize,
) -> Result<(), DropColumnError> {
    for column in columns {
        for slot in 0..key_count {
            let key = catalog.key(slot);
            if key.child != table
                || !(0..key.column_count).any(|index| catalog.child_column(slot, index) == column)
            {
                continue;
            }
            let mut removed = false;
            for action in 0..action_count {
                let name = catalog.drop_action(action).ok_or(DropColumnError::InvalidAction)?;
                if catalog.names_equal(key.name, name) {
                    removed = true;
                    break;
                }
            }
            if !removed {
                return Err(DropColumnError::RetainedForeignKey(column));
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProjectionSide {
    Child,
    Parent,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ProjectionError<E> {
    MissingColumn,
    Catalog(E),
}

pub(crate) trait ColumnProjection {
    type Error;

    fn column_id(&self, side: ProjectionSide, slot: usize) -> Option<u64>;
    fn append_column_id(&mut self, side: ProjectionSide, id: u64) -> Result<(), Self::Error>;
}

pub(crate) fn project_columns<C: ColumnProjection>(
    catalog: &mut C,
    child_count: usize,
    parent_count: Option<usize>,
    first: ProjectionSide,
) -> Result<(), ProjectionError<C::Error>> {
    use ProjectionSide::{Child, Parent};

    let child = (Child, child_count);
    let parent = (Parent, parent_count.unwrap_or_default());
    let groups = match first {
        Child => [child, parent],
        Parent => [parent, child],
    };
    for (side, count) in groups {
        for slot in 0..count {
            let id = catalog
                .column_id(side, slot)
                .ok_or(ProjectionError::MissingColumn)?;
            catalog
                .append_column_id(side, id)
                .map_err(ProjectionError::Catalog)?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub enum Action {
    Restrict,
    Cascade,
    SetNull,
    NoAction,
}

pub struct Actions {
    pub update: Action,
    pub delete: Action,
}

pub enum ActionError {
    InvalidOptions,
    SetDefault,
}

pub struct ForeignKeyDeclaration<'a> {
    pub parent: TableNameSyntax<'a>,
    pub name: Option<&'a [u8]>,
    pub columns: Vec<&'a [u8]>,
    pub parent_columns: Vec<&'a [u8]>,
    // Parent name resolution reports errors before reference actions.
    pub actions: Result<Actions, ActionError>,
}

impl<'a> ForeignKeyDeclaration<'a> {
    pub fn bind(syntax: ForeignKeySyntax<'a>) -> Self {
        let actions = Actions::bind(syntax.actions());
        Self {
            columns: syntax.columns().collect(),
            parent_columns: syntax.parent_columns().collect(),
            parent: syntax.parent,
            name: syntax.name,
            actions,
        }
    }
}

impl Actions {
    fn bind(
        options: impl ExactSizeIterator<Item = (ReferenceEvent, ReferenceAction)>,
    ) -> Result<Self, ActionError> {
        if options.len() > 2 {
            return Err(ActionError::InvalidOptions);
        }
        let mut update = None;
        let mut delete = None;
        for (event, action) in options {
            let action = match action {
                ReferenceAction::Restrict => Action::Restrict,
                ReferenceAction::Cascade => Action::Cascade,
                ReferenceAction::SetNull => Action::SetNull,
                ReferenceAction::NoAction => Action::NoAction,
                ReferenceAction::SetDefault => return Err(ActionError::SetDefault),
            };
            let slot = match event {
                ReferenceEvent::Update => &mut update,
                ReferenceEvent::Delete => &mut delete,
            };
            if slot.replace(action).is_some() {
                return Err(ActionError::InvalidOptions);
            }
        }
        Ok(Self {
            update: update.unwrap_or(Action::Restrict),
            delete: delete.unwrap_or(Action::Restrict),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StorageClass {
    Float,
    Double,
    DecimalInteger,
    Number,
    String,
    Other,
}

pub(crate) struct StorageColumn {
    pub code: i32,
    pub class: StorageClass,
    pub collation: i32,
    pub length: i32,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ColumnError {
    Arity,
    TooManyColumns,
    MissingColumn,
    Incompatible,
    ShortChildColumn,
}

pub(crate) trait ColumnCatalog {
    fn same_name(&self, slot: usize) -> bool;
    fn column_pair(&mut self, slot: usize) -> Option<(StorageColumn, StorageColumn)>;
}

pub(crate) fn validate_columns(
    catalog: &mut impl ColumnCatalog,
    child_count: usize,
    parent_count: usize,
    max_columns: usize,
    same_table: bool,
) -> Result<(), ColumnError> {
    use ColumnError::*;
    use StorageClass::*;

    if child_count != parent_count {
        return Err(Arity);
    }
    if child_count > max_columns {
        return Err(TooManyColumns);
    }
    for slot in 0..child_count {
        if same_table && catalog.same_name(slot) {
            return Err(Incompatible);
        }
        let (child, parent) = catalog.column_pair(slot).ok_or(MissingColumn)?;
        if child.code != parent.code
            && !matches!(
                (child.class, parent.class),
                (Float, Float) | (Double, Double) | (DecimalInteger, Number) | (Number, DecimalInteger)
            )
        {
            return Err(Incompatible);
        }
        if child.class == String {
            if child.collation != parent.collation {
                return Err(Incompatible);
            }
            if child.length < parent.length {
                return Err(ShortChildColumn);
            }
        }
    }
    Ok(())
}

pub(crate) struct StoredColumnLayout {
    pub child_count: usize,
    pub parent_count: usize,
    pub same_table: bool,
}

pub(crate) trait CreateGeneration {
    type Error;

    fn reserve_keys(&mut self, count: usize) -> Result<(), Self::Error>;
    fn admit(&mut self, slot: usize) -> Result<bool, Self::Error>;
    fn stage_mock(&mut self) -> Result<(), Self::Error>;
    fn bind_columns(&mut self) -> Result<(), Self::Error>;
    fn append_child_key(&mut self) -> Result<(), Self::Error>;
    fn append_mock_key(&mut self) -> Result<(), Self::Error>;
    fn collect_mock_parents(&mut self) -> Result<(), Self::Error>;
    fn prepare_replacement(&mut self, id: u64) -> Result<bool, Self::Error>;
    fn append_replacement(&mut self) -> Result<(), Self::Error>;
}

pub(crate) fn generate_create_keys<C: CreateGeneration>(
    catalog: &mut C,
    count: usize,
    replacement: Option<u64>,
) -> Result<(), C::Error> {
    catalog.reserve_keys(count)?;
    for slot in 0..count {
        let uses_mock = catalog.admit(slot)?;
        if uses_mock {
            catalog.stage_mock()?;
        }
        catalog.bind_columns()?;
        catalog.append_child_key()?;
        if uses_mock {
            catalog.append_mock_key()?;
        }
    }
    catalog.collect_mock_parents()?;
    if let Some(id) = replacement {
        if catalog.prepare_replacement(id)? {
            catalog.append_replacement()?;
        }
    }
    Ok(())
}

pub(crate) trait ReplacementColumnCatalog: ColumnCatalog {
    type Error;

    fn load_child(&mut self, foreign_key: usize) -> Result<Option<StoredColumnLayout>, Self::Error>;
    fn has_stored_child_column(&self, slot: usize) -> bool;
    fn has_stored_parent_name(&self, slot: usize) -> bool;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReplacementColumnError<E> {
    Service(E),
    MissingChild,
    InvalidCatalog,
    Columns(ColumnError),
}

pub(crate) fn check_replacement_columns<C: ReplacementColumnCatalog>(
    catalog: &mut C,
    foreign_keys: usize,
    max_columns: usize,
) -> Result<(), ReplacementColumnError<C::Error>> {
    use ReplacementColumnError::*;

    for slot in 0..foreign_keys {
        let layout = catalog.load_child(slot).map_err(Service)?.ok_or(MissingChild)?;
        if !(0..layout.child_count).all(|slot| catalog.has_stored_child_column(slot))
            || !(0..layout.parent_count).all(|slot| catalog.has_stored_parent_name(slot))
        {
            return Err(InvalidCatalog);
        }
        validate_columns(catalog, layout.child_count, layout.parent_count, max_columns, layout.same_table)
            .map_err(Columns)?;
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SelfReferenceError {
    Empty,
    Overlap,
}

pub(crate) fn validate_self_reference(
    child: &[&[u8]],
    parent: &[&[u8]],
) -> Result<(), SelfReferenceError> {
    if child.is_empty() || parent.is_empty() {
        Err(SelfReferenceError::Empty)
    } else if parent.iter().any(|column| child.contains(column)) {
        Err(SelfReferenceError::Overlap)
    } else {
        Ok(())
    }
}

pub(crate) struct ActionColumn {
    pub id: u64,
    pub generated: bool,
    pub nullable: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SetNullError<E> {
    MissingColumn,
    GeneratedColumn,
    NotNullable(usize),
    StoredGeneratedBase,
    Catalog(E),
}

pub(crate) trait ActionCatalog {
    type Error;

    fn child_column(&self, slot: usize) -> Option<ActionColumn>;
    fn stored_generated_base(&self, column: u64) -> Result<bool, Self::Error>;
}

pub(crate) fn validate_set_null<C: ActionCatalog>(
    catalog: &C,
    child_count: usize,
    on_delete: bool,
    on_update: bool,
) -> Result<(), SetNullError<C::Error>> {
    use SetNullError::*;
    if on_delete || on_update {
        for slot in 0..child_count {
            let column = catalog.child_column(slot).ok_or(MissingColumn)?;
            if column.generated {
                return Err(GeneratedColumn);
            }
            if !column.nullable {
                return Err(NotNullable(slot));
            }
            if catalog.stored_generated_base(column.id).map_err(Catalog)? {
                return Err(StoredGeneratedBase);
            }
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ParentLookupError<E> {
    Missing(E),
    Catalog(E),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ParentBindingError<E> {
    Catalog(E),
    CrossDatabaseMock,
    CannotAdd,
}

pub(crate) trait ParentCatalog {
    type Error;

    fn bind_self_parent(&mut self) -> Result<(), Self::Error>;
    fn lookup_named_parent(&mut self) -> Result<(), ParentLookupError<Self::Error>>;
    fn foreign_key_checks(&self) -> bool;
    fn mark_mock_parent(&mut self);
    fn child_is_user_table(&self) -> bool;
    fn parent_is_user_table(&self) -> bool;
    fn track_mock_parent(&mut self) -> Result<(), Self::Error>;
    fn validate_column_types(&mut self) -> Result<(), Self::Error>;
    fn bind_parent_index(&mut self) -> Result<bool, Self::Error>;
    fn track_named_parent(&mut self) -> Result<(), Self::Error>;
    fn validate_referential_action(&self) -> Result<(), Self::Error>;
}

pub(crate) fn bind_parent<C: ParentCatalog>(
    catalog: &mut C,
    same_database: bool,
    same_table_name: bool,
    mut mock: bool,
) -> Result<(), ParentBindingError<C::Error>> {
    use ParentBindingError::*;

    let self_reference = same_database && same_table_name;
    if self_reference {
        catalog.bind_self_parent().map_err(Catalog)?;
    } else if let Err(error) = catalog.lookup_named_parent() {
        match error {
            ParentLookupError::Missing(_) if !catalog.foreign_key_checks() => {
                if !same_database {
                    return Err(CrossDatabaseMock);
                }
                catalog.mark_mock_parent();
                mock = true;
            }
            ParentLookupError::Missing(code) | ParentLookupError::Catalog(code) => {
                return Err(Catalog(code));
            }
        }
    }

    if !catalog.child_is_user_table() {
        return Err(CannotAdd);
    }
    if mock {
        catalog.track_mock_parent().map_err(Catalog)?;
    } else {
        if !catalog.parent_is_user_table() {
            return Err(CannotAdd);
        }
        catalog.validate_column_types().map_err(Catalog)?;
        if !catalog.bind_parent_index().map_err(Catalog)? {
            return Err(CannotAdd);
        }
        if !self_reference {
            catalog.track_named_parent().map_err(Catalog)?;
        }
    }
    catalog.validate_referential_action().map_err(Catalog)?;
    if !self_reference && !mock {
        catalog.lookup_named_parent().map_err(|error| match error {
            ParentLookupError::Missing(code) | ParentLookupError::Catalog(code) => Catalog(code),
        })?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum IndexBinding {
    Resolver,
    SelfUnique,
    SelfPrefix,
}

pub(crate) struct ReferenceIndex {
    pub id: Option<u64>,
    pub unique: bool,
    pub column_count: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Reference {
    Primary,
    Unique(Option<u64>),
    Prefix(Option<u64>),
}

pub(crate) trait IndexCatalog {
    type Error;

    fn primary(&mut self) -> Result<ReferenceIndex, Self::Error>;
    fn index_count(&mut self) -> Result<usize, Self::Error>;
    fn index(&mut self, slot: usize, unique_only: bool) -> Result<Option<ReferenceIndex>, Self::Error>;
    fn column(&self, slot: usize) -> &[u8];
}

pub(crate) fn matches_prefix<'a>(
    referenced: &[&[u8]],
    columns: impl ExactSizeIterator<Item = &'a [u8]>,
    equal: impl Fn(&[u8], &[u8]) -> bool,
) -> bool {
    !referenced.is_empty()
        && referenced.len() <= columns.len()
        && columns.take(referenced.len()).all(|column| {
            referenced.iter().any(|reference| equal(column, reference))
        })
}

pub(crate) fn bind_reference_index<C: IndexCatalog>(
    catalog: &mut C,
    mode: IndexBinding,
    referenced: &[&[u8]],
    equal: impl Fn(&[u8], &[u8]) -> bool,
) -> Result<Option<Reference>, C::Error> {
    let matches = |catalog: &C, key: &ReferenceIndex| {
        matches_prefix(referenced, (0..key.column_count).map(|slot| catalog.column(slot)), &equal)
    };
    if mode != IndexBinding::SelfUnique {
        let primary = catalog.primary()?;
        if matches(catalog, &primary) {
            return Ok(Some(if mode == IndexBinding::Resolver && referenced.len() == primary.column_count {
                Reference::Primary
            } else {
                Reference::Prefix(primary.id)
            }));
        }
    }
    let mut fallback = None;
    for slot in 0..catalog.index_count()? {
        let Some(index) = catalog.index(slot, mode == IndexBinding::SelfUnique)? else {
            continue;
        };
        let complete = referenced.len() == index.column_count;
        if (mode == IndexBinding::SelfUnique && (!index.unique || !complete))
            || !matches(catalog, &index)
        {
            continue;
        }
        if mode != IndexBinding::SelfPrefix && index.unique && complete {
            return Ok(Some(Reference::Unique(index.id)));
        }
        let reference = Reference::Prefix(index.id);
        if mode == IndexBinding::SelfPrefix {
            return Ok(Some(reference));
        }
        fallback = Some(reference);
    }
    Ok(fallback)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct StoredCatalog {
        name_reads: std::collections::VecDeque<Result<bool, i32>>,
        reference: Option<CatalogReference>,
        lookup: Option<CatalogParentLookup>,
        parent: Option<CatalogParent>,
    }

    impl CatalogAdmission for StoredCatalog {
        type Error = i32;

        fn name_exists(&mut self) -> Result<bool, i32> {
            self.name_reads.pop_front().expect("unexpected constraint lookup")
        }

        fn bind_reference(&mut self, reference: CatalogReference) -> Result<(), i32> {
            self.reference = Some(reference);
            Ok(())
        }

        fn lookup_parent(&mut self, lookup: CatalogParentLookup) -> Result<Option<CatalogParent>, i32> {
            self.lookup = Some(lookup);
            Ok(self.parent.take())
        }
    }

    fn catalog_request(operation: CatalogOperation) -> CatalogRequest {
        CatalogRequest {
            operation,
            self_reference: false,
            mock: false,
            empty_name: false,
            reference: CatalogReference::Index,
            inner: false,
            child_has_session: false,
        }
    }

    #[test]
    fn stored_foreign_key_checks_catalog_names_first() {
        let mut catalog = StoredCatalog {
            name_reads: [Ok(true), Ok(true), Err(-1)].into(),
            ..StoredCatalog::default()
        };
        assert_eq!(
            admit_catalog_foreign_key(&mut catalog, catalog_request(CatalogOperation::Create)),
            Err(CatalogAdmissionError::DuplicateName)
        );
        assert_eq!(
            admit_catalog_foreign_key(&mut catalog, catalog_request(CatalogOperation::AlterState)),
            Err(CatalogAdmissionError::Service(-1))
        );
        assert_eq!(catalog.lookup, None);
        assert_eq!(catalog.reference, None);
    }

    #[test]
    fn mock_create_skips_parent_lookup_but_alter_checks_for_a_real_parent() {
        let mut catalog = StoredCatalog {
            name_reads: [Ok(false), Ok(false)].into(),
            parent: Some(CatalogParent {
                temporary: false,
                has_session: false,
                recycled: false,
                same_table_id: false,
            }),
            ..StoredCatalog::default()
        };
        let mut create = catalog_request(CatalogOperation::Create);
        create.mock = true;
        assert_eq!(admit_catalog_foreign_key(&mut catalog, create), Ok(CatalogTarget::Mock));
        assert_eq!(catalog.reference, Some(CatalogReference::Copy));
        assert_eq!(catalog.lookup, None);

        let mut alter = catalog_request(CatalogOperation::AlterAdd);
        alter.mock = true;
        assert_eq!(admit_catalog_foreign_key(&mut catalog, alter), Err(CatalogAdmissionError::Unexpected));
        assert_eq!(catalog.lookup, Some(CatalogParentLookup::EffectiveName));
    }

    #[test]
    fn hidden_parent_precedes_recycle_bin_diagnostic_on_create() {
        let mut catalog = StoredCatalog {
            name_reads: [Ok(false)].into(),
            parent: Some(CatalogParent {
                temporary: false,
                has_session: true,
                recycled: true,
                same_table_id: true,
            }),
            ..StoredCatalog::default()
        };
        let mut create = catalog_request(CatalogOperation::Create);
        create.self_reference = true;
        create.child_has_session = true;
        assert_eq!(admit_catalog_foreign_key(&mut catalog, create), Err(CatalogAdmissionError::HiddenParent));
        assert_eq!(catalog.reference, Some(CatalogReference::Index));
        assert_eq!(catalog.lookup, Some(CatalogParentLookup::SelfReference));
    }

    struct DropCatalogFixture<'a> {
        keys: &'a [(u64, &'a [u8], &'a [u64], bool)],
        actions: &'a [Option<&'a [u8]>],
    }

    impl DropCatalog for DropCatalogFixture<'_> {
        fn key(&self, slot: usize) -> DropKey<'_> {
            let (child, name, columns, mock) = self.keys[slot];
            DropKey { name, child, column_count: columns.len(), mock }
        }

        fn child_column(&self, key: usize, slot: usize) -> u64 {
            self.keys[key].2[slot]
        }

        fn drop_action(&self, slot: usize) -> Option<&[u8]> {
            self.actions[slot]
        }

        fn names_equal(&self, left: &[u8], right: &[u8]) -> bool {
            left.eq_ignore_ascii_case(right)
        }
    }

    #[test]
    fn drop_foreign_key_selects_the_first_matching_child_owned_record() {
        let catalog = DropCatalogFixture {
            keys: &[(2, b"fk", &[10], false), (1, b"fk", &[11], true), (1, b"FK", &[12], false)],
            actions: &[],
        };
        assert_eq!(select_drop_key(&catalog, 1, b"Fk", 3), Some((1, true)));
        assert_eq!(select_drop_key(&catalog, 3, b"fk", 3), None);
    }

    #[test]
    fn dropping_a_child_column_requires_every_referencing_constraint_to_be_dropped() {
        let mut catalog = DropCatalogFixture {
            keys: &[(2, b"parent_only", &[10], false), (1, b"first", &[10], false), (1, b"second", &[10], true)],
            actions: &[Some(b"FIRST")],
        };
        assert_eq!(
            admit_drop_columns(&catalog, 1, [99, 10], 3, 1),
            Err(DropColumnError::RetainedForeignKey(10))
        );
        catalog.actions = &[Some(b"FIRST"), None, Some(b"second")];
        assert_eq!(
            admit_drop_columns(&catalog, 1, [10], 3, 3),
            Err(DropColumnError::InvalidAction)
        );
        catalog.actions = &[Some(b"FIRST"), Some(b"second"), None];
        assert_eq!(admit_drop_columns(&catalog, 1, [10], 3, 3), Ok(()));
    }

    #[derive(Default)]
    struct Projection {
        children: Vec<u64>,
        parents: Vec<u64>,
        written: Vec<(ProjectionSide, u64)>,
        fail_after: Option<usize>,
    }

    impl ColumnProjection for Projection {
        type Error = i32;

        fn column_id(&self, side: ProjectionSide, slot: usize) -> Option<u64> {
            match side {
                ProjectionSide::Child => &self.children,
                ProjectionSide::Parent => &self.parents,
            }
            .get(slot)
            .copied()
        }

        fn append_column_id(&mut self, side: ProjectionSide, id: u64) -> Result<(), i32> {
            if self.fail_after == Some(self.written.len()) {
                return Err(-1);
            }
            self.written.push((side, id));
            Ok(())
        }
    }

    #[test]
    fn catalog_projection_preserves_declared_column_order_and_first_failure() {
        use ProjectionSide::{Child, Parent};
        let mut catalog = Projection {
            children: vec![18, 16],
            parents: vec![32],
            fail_after: Some(1),
            ..Projection::default()
        };
        assert_eq!(
            project_columns(&mut catalog, 2, Some(2), Parent),
            Err(ProjectionError::MissingColumn)
        );
        assert_eq!(catalog.written, [(Parent, 32)]);

        catalog.written.clear();
        assert_eq!(
            project_columns(&mut catalog, 2, Some(2), Child),
            Err(ProjectionError::Catalog(-1))
        );
        assert_eq!(catalog.written, [(Child, 18)]);

        catalog.written.clear();
        catalog.fail_after = None;
        assert_eq!(project_columns(&mut catalog, 2, None, Parent), Ok(()));
        assert_eq!(catalog.written, [(Child, 18), (Child, 16)]);
    }

    #[derive(Default)]
    struct Names {
        timestamp: i64,
        published: Vec<u8>,
        reserved: Vec<Vec<u8>>,
    }

    impl NameCatalog for Names {
        type Error = ();

        fn timestamp(&mut self) -> i64 {
            self.timestamp += 1;
            self.timestamp
        }

        fn publish_and_reserve(
            &mut self,
            candidate: &[u8],
            reservation: NameReservation,
        ) -> Result<bool, Self::Error> {
            let previous = std::mem::replace(&mut self.published, candidate.to_vec());
            let name = match reservation {
                NameReservation::Published => self.published.clone(),
                NameReservation::Previous => previous,
            };
            if self.reserved.contains(&name) {
                Ok(true)
            } else {
                self.reserved.push(name);
                Ok(false)
            }
        }
    }

    #[test]
    fn generated_foreign_key_name_retries_a_reserved_previous_name() {
        let mut names = Names::default();
        assert_eq!(bind_name(&mut names, None, b"abcdef", 3), Ok(()));
        assert_eq!(names.published, b"abc_OBFK_1");
        assert_eq!(names.reserved, [b"".to_vec()]);

        names.published.clear();
        assert_eq!(bind_name(&mut names, None, b"ab\0def", 6), Ok(()));
        assert_eq!(names.published, b"ab_OBFK_3");
        assert_eq!(names.reserved, [b"".to_vec(), b"ab_OBFK_2".to_vec()]);
    }

    #[test]
    fn explicit_foreign_key_names_require_a_nonempty_unreserved_name() {
        let mut names = Names::default();
        assert_eq!(
            bind_name(&mut names, Some(b""), b"t", 60),
            Err(NameBindingError::Empty)
        );
        assert_eq!(bind_name(&mut names, Some(b"keep"), b"t", 60), Ok(()));
        assert_eq!(
            bind_name(&mut names, Some(b"keep"), b"t", 60),
            Err(NameBindingError::Duplicate)
        );
        assert_eq!(names.timestamp, 0);
    }

    #[derive(Default)]
    struct Parents {
        steps: std::cell::RefCell<Vec<&'static str>>,
        lookup: std::collections::VecDeque<Result<(), ParentLookupError<i32>>>,
        checks: bool,
        action_error: Option<i32>,
    }

    impl Parents {
        fn record(&self, step: &'static str) {
            self.steps.borrow_mut().push(step);
        }
    }

    impl ParentCatalog for Parents {
        type Error = i32;

        fn bind_self_parent(&mut self) -> Result<(), i32> {
            self.record("self");
            Ok(())
        }

        fn lookup_named_parent(&mut self) -> Result<(), ParentLookupError<i32>> {
            self.record("lookup");
            self.lookup.pop_front().unwrap()
        }

        fn foreign_key_checks(&self) -> bool {
            self.record("checks");
            self.checks
        }

        fn mark_mock_parent(&mut self) {
            self.record("mark mock");
        }

        fn child_is_user_table(&self) -> bool {
            self.record("child kind");
            true
        }

        fn parent_is_user_table(&self) -> bool {
            self.record("parent kind");
            true
        }

        fn track_mock_parent(&mut self) -> Result<(), i32> {
            self.record("mock dependency");
            Ok(())
        }

        fn validate_column_types(&mut self) -> Result<(), i32> {
            self.record("types");
            Ok(())
        }

        fn bind_parent_index(&mut self) -> Result<bool, i32> {
            self.record("index");
            Ok(true)
        }

        fn track_named_parent(&mut self) -> Result<(), i32> {
            self.record("table dependency");
            Ok(())
        }

        fn validate_referential_action(&self) -> Result<(), i32> {
            self.record("action");
            self.action_error.map_or(Ok(()), Err)
        }
    }

    #[test]
    fn missing_parent_checks_precede_mock_binding_and_referential_action() {
        use ParentBindingError::*;
        let mut catalog = Parents {
            lookup: [Err(ParentLookupError::Missing(-1))].into(),
            checks: true,
            action_error: Some(-2),
            ..Parents::default()
        };
        assert_eq!(bind_parent(&mut catalog, true, false, false), Err(Catalog(-1)));
        assert_eq!(*catalog.steps.borrow(), ["lookup", "checks"]);

        catalog.steps.get_mut().clear();
        catalog.lookup = [Err(ParentLookupError::Missing(-1))].into();
        catalog.checks = false;
        assert_eq!(bind_parent(&mut catalog, false, false, false), Err(CrossDatabaseMock));
        assert_eq!(*catalog.steps.borrow(), ["lookup", "checks"]);

        catalog.steps.get_mut().clear();
        catalog.lookup = [Err(ParentLookupError::Missing(-1))].into();
        assert_eq!(bind_parent(&mut catalog, true, false, false), Err(Catalog(-2)));
        assert_eq!(*catalog.steps.borrow(), [
            "lookup", "checks", "mark mock", "child kind", "mock dependency", "action",
        ]);
    }

    #[test]
    fn self_reference_skips_named_dependencies_and_cross_database_homonym_rechecks_after_action() {
        let mut catalog = Parents::default();
        assert_eq!(bind_parent(&mut catalog, true, true, false), Ok(()));
        assert_eq!(*catalog.steps.borrow(), ["self", "child kind", "parent kind", "types", "index", "action"]);

        catalog.steps.get_mut().clear();
        catalog.lookup = [Ok(()), Err(ParentLookupError::Catalog(-3))].into();
        assert_eq!(
            bind_parent(&mut catalog, false, true, false),
            Err(ParentBindingError::Catalog(-3))
        );
        assert_eq!(*catalog.steps.borrow(), [
            "lookup", "child kind", "parent kind", "types", "index", "table dependency", "action", "lookup",
        ]);
    }

    struct ActionColumns {
        generated: bool,
        nullable: bool,
        stored: Result<bool, i32>,
    }

    impl ActionCatalog for ActionColumns {
        type Error = i32;

        fn child_column(&self, slot: usize) -> Option<ActionColumn> {
            (slot == 0).then_some(ActionColumn {
                id: 7,
                generated: self.generated,
                nullable: self.nullable,
            })
        }

        fn stored_generated_base(&self, column: u64) -> Result<bool, i32> {
            assert_eq!(column, 7);
            self.stored
        }
    }

    #[test]
    fn set_null_validates_the_first_column_in_diagnostic_order() {
        use SetNullError::*;
        let mut catalog = ActionColumns {
            generated: true,
            nullable: false,
            stored: Err(-10),
        };
        assert_eq!(validate_set_null(&catalog, 2, false, false), Ok(()));
        assert_eq!(validate_set_null(&catalog, 2, true, false), Err(GeneratedColumn));
        catalog.generated = false;
        assert_eq!(validate_set_null(&catalog, 2, false, true), Err(NotNullable(0)));
        catalog.nullable = true;
        assert_eq!(validate_set_null(&catalog, 2, true, true), Err(Catalog(-10)));
        catalog.stored = Ok(true);
        assert_eq!(validate_set_null(&catalog, 2, true, false), Err(StoredGeneratedBase));
        catalog.stored = Ok(false);
        assert_eq!(validate_set_null(&catalog, 1, true, false), Ok(()));
        assert_eq!(validate_set_null(&catalog, 2, true, false), Err(MissingColumn));
    }

    #[test]
    fn self_reference_checks_overlap_across_positions_with_exact_names() {
        assert_eq!(validate_self_reference(&[], &[b"a"]), Err(SelfReferenceError::Empty));
        assert_eq!(
            validate_self_reference(&[b"a", b"b"], &[b"b", b"c"]),
            Err(SelfReferenceError::Overlap)
        );
        assert_eq!(validate_self_reference(&[b"a", b"b"], &[b"B", b"c"]), Ok(()));
    }

    type Key = (u64, bool, &'static [&'static [u8]]);

    struct Indexes {
        primary: &'static [&'static [u8]],
        keys: &'static [Result<Key, ()>],
        columns: &'static [&'static [u8]],
    }

    impl IndexCatalog for Indexes {
        type Error = ();

        fn primary(&mut self) -> Result<ReferenceIndex, ()> {
            self.columns = self.primary;
            Ok(ReferenceIndex { id: Some(9), unique: true, column_count: self.columns.len() })
        }

        fn index_count(&mut self) -> Result<usize, ()> {
            Ok(self.keys.len())
        }

        fn index(&mut self, slot: usize, unique_only: bool) -> Result<Option<ReferenceIndex>, ()> {
            let (id, unique, columns) = self.keys[slot]?;
            self.columns = columns;
            Ok((!unique_only || unique).then_some(ReferenceIndex {
                id: Some(id),
                unique,
                column_count: columns.len(),
            }))
        }

        fn column(&self, slot: usize) -> &[u8] {
            self.columns[slot]
        }
    }

    #[test]
    fn reference_indexes_keep_primary_prefix_and_first_full_unique_priority() {
        let mut catalog = Indexes {
            primary: &[b"a", b"b"],
            keys: &[Err(())],
            columns: &[],
        };
        let bind = |catalog: &mut Indexes, referenced: &[&[u8]]| {
            bind_reference_index(catalog, IndexBinding::Resolver, referenced, u8_slice_eq)
        };
        assert_eq!(bind(&mut catalog, &[b"b", b"a"]), Ok(Some(Reference::Primary)));
        assert_eq!(bind(&mut catalog, &[b"a"]), Ok(Some(Reference::Prefix(Some(9)))));
        assert_eq!(bind(&mut catalog, &[b"b"]), Err(()));
        catalog.keys = &[Ok((10, false, &[b"c", b"d"])), Ok((11, true, &[b"d", b"c"])), Err(())];
        assert_eq!(bind(&mut catalog, &[b"c", b"d"]), Ok(Some(Reference::Unique(Some(11)))));
    }

    fn u8_slice_eq(left: &[u8], right: &[u8]) -> bool {
        left.eq_ignore_ascii_case(right)
    }

    #[test]
    fn physical_self_reference_takes_first_prefix_while_resolver_takes_last() {
        let mut catalog = Indexes {
            primary: &[b"p"],
            keys: &[Ok((10, false, &[b"a", b"b", b"c"])), Ok((11, false, &[b"b", b"a"]))],
            columns: &[],
        };
        for (mode, wanted) in [(IndexBinding::Resolver, 11), (IndexBinding::SelfPrefix, 10)] {
            assert_eq!(
                bind_reference_index(&mut catalog, mode, &[b"B", b"A"], u8_slice_eq),
                Ok(Some(Reference::Prefix(Some(wanted))))
            );
        }
        assert_eq!(
            bind_reference_index(&mut catalog, IndexBinding::SelfUnique, &[b"a", b"b"], u8_slice_eq),
            Ok(None)
        );
        assert_eq!(
            bind_reference_index(&mut catalog, IndexBinding::Resolver, &[b"c"], u8_slice_eq),
            Ok(None)
        );
    }

    fn column(code: i32, class: StorageClass, collation: i32, length: i32) -> StorageColumn {
        StorageColumn { code, class, collation, length }
    }

    struct Columns {
        same_name: bool,
        columns: Option<(StorageColumn, StorageColumn)>,
    }

    impl ColumnCatalog for Columns {
        fn same_name(&self, _: usize) -> bool {
            self.same_name
        }

        fn column_pair(&mut self, _: usize) -> Option<(StorageColumn, StorageColumn)> {
            self.columns.take()
        }
    }

    struct Replacement {
        column: Columns,
        parent_name: bool,
        reads: Vec<usize>,
    }

    #[derive(Default)]
    struct CreateKeys {
        calls: Vec<&'static str>,
        reject_replacement: bool,
    }

    impl CreateGeneration for CreateKeys {
        type Error = &'static str;

        fn reserve_keys(&mut self, count: usize) -> Result<(), Self::Error> {
            assert_eq!(count, 2);
            self.calls.push("reserve");
            Ok(())
        }

        fn admit(&mut self, slot: usize) -> Result<bool, Self::Error> {
            self.calls.push("admit");
            Ok(slot == 0)
        }

        fn stage_mock(&mut self) -> Result<(), Self::Error> {
            self.calls.push("stage mock");
            Ok(())
        }

        fn bind_columns(&mut self) -> Result<(), Self::Error> {
            self.calls.push("bind");
            Ok(())
        }

        fn append_child_key(&mut self) -> Result<(), Self::Error> {
            self.calls.push("child key");
            Ok(())
        }

        fn append_mock_key(&mut self) -> Result<(), Self::Error> {
            self.calls.push("mock key");
            Ok(())
        }

        fn collect_mock_parents(&mut self) -> Result<(), Self::Error> {
            self.calls.push("collect");
            Ok(())
        }

        fn prepare_replacement(&mut self, id: u64) -> Result<bool, Self::Error> {
            assert_eq!(id, 9);
            self.calls.push("replace");
            if self.reject_replacement {
                return Err("missing unique key");
            }
            Ok(true)
        }

        fn append_replacement(&mut self) -> Result<(), Self::Error> {
            self.calls.push("append replacement");
            Ok(())
        }
    }

    #[test]
    fn create_keys_bind_and_append_in_order_before_preparing_replacement() {
        let order = ["reserve", "admit", "stage mock", "bind", "child key", "mock key",
            "admit", "bind", "child key", "collect", "replace"];
        let mut catalog = CreateKeys { reject_replacement: true, ..CreateKeys::default() };
        assert_eq!(generate_create_keys(&mut catalog, 2, Some(9)), Err("missing unique key"));
        assert_eq!(catalog.calls, order);

        let mut catalog = CreateKeys::default();
        assert_eq!(generate_create_keys(&mut catalog, 2, Some(9)), Ok(()));
        assert_eq!(catalog.calls, [order.as_slice(), &["append replacement"]].concat());
    }

    impl ColumnCatalog for Replacement {
        fn same_name(&self, slot: usize) -> bool {
            self.column.same_name(slot)
        }

        fn column_pair(&mut self, slot: usize) -> Option<(StorageColumn, StorageColumn)> {
            self.column.column_pair(slot)
        }
    }

    impl ReplacementColumnCatalog for Replacement {
        type Error = ();

        fn load_child(&mut self, slot: usize) -> Result<Option<StoredColumnLayout>, ()> {
            self.reads.push(slot);
            Ok(Some(StoredColumnLayout { child_count: 1, parent_count: 1, same_table: false }))
        }

        fn has_stored_child_column(&self, _: usize) -> bool {
            true
        }

        fn has_stored_parent_name(&self, _: usize) -> bool {
            self.parent_name
        }
    }

    #[test]
    fn replacement_checks_stored_names_first_and_stops_on_the_first_incompatible_child() {
        let mut catalog = Replacement {
            column: Columns {
                same_name: false,
                columns: Some((
                    column(1, StorageClass::String, 1, 4),
                    column(1, StorageClass::String, 1, 8),
                )),
            },
            parent_name: false,
            reads: vec![],
        };
        assert_eq!(check_replacement_columns(&mut catalog, 2, 1), Err(ReplacementColumnError::InvalidCatalog));
        assert_eq!(catalog.reads, [0]);
        catalog.parent_name = true;
        catalog.reads.clear();
        assert_eq!(
            check_replacement_columns(&mut catalog, 2, 1),
            Err(ReplacementColumnError::Columns(ColumnError::ShortChildColumn))
        );
        assert_eq!(catalog.reads, [0]);
    }

    #[test]
    fn resolves_arity_and_self_reference_before_missing_columns() {
        let mut catalog = Columns { same_name: true, columns: None };
        assert_eq!(validate_columns(&mut catalog, 2, 1, 1, true), Err(ColumnError::Arity));
        assert_eq!(validate_columns(&mut catalog, 2, 2, 1, true), Err(ColumnError::TooManyColumns));
        assert_eq!(validate_columns(&mut catalog, 1, 1, 1, true), Err(ColumnError::Incompatible));
        assert_eq!(validate_columns(&mut catalog, 1, 1, 1, false), Err(ColumnError::MissingColumn));
    }

    #[test]
    fn checks_collation_before_character_width_and_keeps_storage_aliases() {
        use ColumnError::*;
        use StorageClass::*;
        for (child, parent, expected) in [
            (column(1, String, 2, 4), column(1, String, 1, 8), Err(Incompatible)),
            (column(1, String, 1, 4), column(1, String, 1, 8), Err(ShortChildColumn)),
            (column(1, String, 1, 8), column(1, String, 1, 4), Ok(())),
            (column(2, Float, 0, 0), column(3, Float, 0, 0), Ok(())),
            (column(2, Float, 0, 0), column(3, Double, 0, 0), Err(Incompatible)),
            (column(2, DecimalInteger, 0, 0), column(3, Number, 0, 0), Ok(())),
            (column(2, Other, 0, 0), column(3, Other, 0, 0), Err(Incompatible)),
        ] {
            let mut catalog = Columns { same_name: false, columns: Some((child, parent)) };
            assert_eq!(validate_columns(&mut catalog, 1, 1, 1, false), expected);
        }
    }
}

pub(crate) struct ValidationRelation<'a, C> {
    pub database: &'a [u8],
    pub table: &'a [u8],
    pub hint: &'a [u8],
    pub columns: &'a [C],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ValidationSide {
    Source,
    Parent,
    Child,
}

pub(crate) struct ValidationTable {
    pub database_id: u64,
    pub recycled: bool,
}

pub(crate) struct ValidationEndpoints {
    pub parent_id: u64,
    pub child_id: u64,
}

pub(crate) trait ValidationCatalog {
    type Error;

    fn table(&mut self, side: ValidationSide, id: u64) -> Result<Option<ValidationTable>, Self::Error>;

    /// Returns the database's recycle-bin status if it exists.
    fn database(&mut self, side: ValidationSide, id: u64) -> Result<Option<bool>, Self::Error>;

    fn foreign_key(&mut self, id: i64) -> Result<Option<ValidationEndpoints>, Self::Error>;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ValidationCatalogError<E> {
    Catalog(E),
    TableUnavailable,
    ForeignKeyMissing,
    DatabaseMissing,
}

pub(crate) fn bind_validation_catalog<C: ValidationCatalog>(
    catalog: &mut C, source_id: u64, foreign_key_id: i64,
) -> Result<(), ValidationCatalogError<C::Error>> {
    use ValidationCatalogError as Error;
    use ValidationSide::{Child, Parent, Source};

    let source = catalog.table(Source, source_id).map_err(Error::Catalog)?
        .filter(|table| !table.recycled).ok_or(Error::TableUnavailable)?;
    // Recycling a database can leave its table visible after removing its foreign keys.
    if catalog.database(Source, source.database_id).map_err(Error::Catalog)? != Some(false) {
        return Err(Error::TableUnavailable);
    }
    let endpoints = catalog.foreign_key(foreign_key_id).map_err(Error::Catalog)?
        .ok_or(Error::ForeignKeyMissing)?;
    let parent = catalog.table(Parent, endpoints.parent_id).map_err(Error::Catalog)?
        .ok_or(Error::TableUnavailable)?;
    let child = catalog.table(Child, endpoints.child_id).map_err(Error::Catalog)?
        .ok_or(Error::TableUnavailable)?;
    catalog.database(Child, child.database_id).map_err(Error::Catalog)?
        .ok_or(Error::DatabaseMissing)?;
    catalog.database(Parent, parent.database_id).map_err(Error::Catalog)?
        .ok_or(Error::DatabaseMissing)?;
    Ok(())
}

pub(crate) trait ValidationPublisher {
    type Error;

    fn prepare(&mut self) -> Result<usize, Self::Error>;
    fn prepare_timeout(&mut self) -> Result<(), Self::Error>;
    fn before_update(&mut self);
    fn mark_validated(&mut self);
    fn refresh_table_name(&mut self) -> Result<(), Self::Error>;
    fn publish_named(&mut self) -> Result<(), Self::Error>;
    fn publish_hidden(&mut self) -> Result<(), Self::Error>;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ValidationPublicationError<E> {
    InvalidKeyCount,
    Service(E),
}

pub(crate) fn publish_validation<P: ValidationPublisher>(
    publisher: &mut P, hidden_table: bool,
) -> Result<(), ValidationPublicationError<P::Error>> {
    use ValidationPublicationError::{InvalidKeyCount, Service};

    if publisher.prepare().map_err(Service)? != 1 {
        return Err(InvalidKeyCount);
    }
    publisher.prepare_timeout().map_err(Service)?;
    publisher.before_update();
    publisher.mark_validated();
    if hidden_table {
        publisher.publish_hidden().map_err(Service)
    } else {
        publisher.refresh_table_name().map_err(Service)?;
        publisher.publish_named().map_err(Service)
    }
}

pub(crate) trait ValidationRollback {
    type Error;

    fn prepare(&mut self) -> Result<(), Self::Error>;
    fn refresh_table_name(&mut self) -> Result<bool, Self::Error>;
    fn state(&self) -> crate::check_constraint::ConstraintRollbackState;
    fn prepare_drop(&mut self) -> Result<(), Self::Error>;
    fn restore_state(
        &mut self, enabled: Option<bool>, relied: Option<bool>, validated: Option<bool>,
    ) -> Result<(), Self::Error>;
    fn before_timeout(&mut self);
    fn prepare_timeout(&mut self) -> Result<(), Self::Error>;
    fn mark_internal(&mut self);
}

pub(crate) fn prepare_validation_rollback<R: ValidationRollback>(
    rollback: &mut R, added: bool, hidden_table: bool,
) -> Result<(), R::Error> {
    use crate::check_constraint::{plan_constraint_rollback, ConstraintRollback};

    let prepared = (|| {
        rollback.prepare()?;
        if !hidden_table && !rollback.refresh_table_name()? {
            return Ok(false);
        }
        let state = rollback.state();
        match plan_constraint_rollback(added, state.enabled, state.relied, state.validated) {
            ConstraintRollback::DropAdded => rollback.prepare_drop()?,
            ConstraintRollback::RestoreState { enabled, relied, validated } => {
                rollback.restore_state(enabled, relied, validated)?;
            }
        }
        Ok(true)
    })();
    rollback.before_timeout();
    if prepared? {
        rollback.prepare_timeout()?;
        rollback.mark_internal();
    }
    Ok(())
}

fn push_validation_projection<C: AsRef<[u8]>>(sql: &mut Vec<u8>, source: &ValidationRelation<'_, C>) {
    for (index, column) in source.columns.iter().enumerate() {
        if index != 0 {
            sql.extend_from_slice(b", ");
        }
        crate::sql_text::append_quoted_identifier(sql, column.as_ref());
    }
    sql.extend_from_slice(b" FROM ");
    crate::sql_text::append_quoted_identifier(sql, source.database);
    sql.push(b'.');
    crate::sql_text::append_quoted_identifier(sql, source.table);
}

#[cfg(test)]
mod validation_rollback_tests {
    use super::*;
    use crate::check_constraint::{ChangedFlag, ConstraintRollbackState};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Step {
        Copy,
        Refresh,
        Drop,
        Restore(Option<bool>, Option<bool>, Option<bool>),
        Sync,
        Timeout,
        Internal,
    }

    #[derive(Default)]
    struct TestRollback {
        missing: bool,
        fail_at: Option<Step>,
        steps: Vec<Step>,
    }

    impl TestRollback {
        fn record(&mut self, step: Step) -> Result<(), Step> {
            self.steps.push(step);
            if self.fail_at == Some(step) { Err(step) } else { Ok(()) }
        }
    }

    impl ValidationRollback for TestRollback {
        type Error = Step;

        fn prepare(&mut self) -> Result<(), Step> {
            self.record(Step::Copy)
        }

        fn refresh_table_name(&mut self) -> Result<bool, Step> {
            self.record(Step::Refresh)?;
            Ok(!self.missing)
        }

        fn state(&self) -> ConstraintRollbackState {
            ConstraintRollbackState {
                enabled: ChangedFlag { modified: true, current: false },
                relied: ChangedFlag { modified: false, current: true },
                validated: ChangedFlag { modified: true, current: true },
            }
        }

        fn prepare_drop(&mut self) -> Result<(), Step> {
            self.record(Step::Drop)
        }

        fn restore_state(&mut self, enabled: Option<bool>, relied: Option<bool>, validated: Option<bool>) -> Result<(), Step> {
            self.record(Step::Restore(enabled, relied, validated))
        }

        fn before_timeout(&mut self) {
            self.steps.push(Step::Sync);
        }

        fn prepare_timeout(&mut self) -> Result<(), Step> {
            self.record(Step::Timeout)
        }

        fn mark_internal(&mut self) {
            self.steps.push(Step::Internal);
        }
    }

    #[test]
    fn prepares_a_drop_or_restores_only_changed_flags() {
        use Step::*;
        let mut ordinary = TestRollback::default();
        assert_eq!(prepare_validation_rollback(&mut ordinary, true, false), Ok(()));
        assert_eq!(ordinary.steps, [Copy, Refresh, Drop, Sync, Timeout, Internal]);

        let mut hidden = TestRollback::default();
        assert_eq!(prepare_validation_rollback(&mut hidden, false, true), Ok(()));
        assert_eq!(hidden.steps, [Copy, Restore(Some(true), None, Some(false)), Sync, Timeout, Internal]);
    }

    #[test]
    fn missing_objects_and_errors_keep_the_sync_point_without_marking_internal() {
        use Step::*;
        let mut missing = TestRollback { missing: true, ..TestRollback::default() };
        assert_eq!(prepare_validation_rollback(&mut missing, true, false), Ok(()));
        assert_eq!(missing.steps, [Copy, Refresh, Sync]);

        for (failure, expected) in [
            (Copy, &[Copy, Sync][..]),
            (Refresh, &[Copy, Refresh, Sync]),
            (Drop, &[Copy, Refresh, Drop, Sync]),
            (Timeout, &[Copy, Refresh, Drop, Sync, Timeout]),
        ] {
            let mut rollback = TestRollback { fail_at: Some(failure), ..TestRollback::default() };
            assert_eq!(prepare_validation_rollback(&mut rollback, true, false), Err(failure));
            assert_eq!(rollback.steps, expected);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ValidationQueryError {
    EmptyProjection,
    Allocation,
}

pub(crate) fn foreign_key_validation_query<C: AsRef<[u8]>>(
    child: &ValidationRelation<'_, C>, parent: &ValidationRelation<'_, C>,
) -> Result<Vec<u8>, ValidationQueryError> {
    if child.columns.is_empty() || parent.columns.is_empty() {
        return Err(ValidationQueryError::EmptyProjection);
    }

    // Each child column occurs twice and quoting can double identifier length.
    // Reserve space for all tokens before emitting SQL.
    let capacity = [child, parent].into_iter().fold(128usize, |size, source| {
        source.columns.iter().fold(
            size.saturating_add(source.database.len().saturating_mul(2))
                .saturating_add(source.table.len().saturating_mul(2))
                .saturating_add(source.hint.len()),
            |size, column| size.saturating_add(column.as_ref().len().saturating_mul(4)).saturating_add(32),
        )
    });
    let mut sql = Vec::new();
    sql.try_reserve_exact(capacity).map_err(|_| ValidationQueryError::Allocation)?;
    sql.extend_from_slice(b"SELECT /*+ ");
    sql.extend_from_slice(child.hint);
    sql.extend_from_slice(b" */");
    push_validation_projection(&mut sql, child);
    sql.extend_from_slice(b" WHERE ");
    for (index, column) in child.columns.iter().enumerate() {
        if index != 0 {
            sql.extend_from_slice(b" AND ");
        }
        crate::sql_text::append_quoted_identifier(&mut sql, column.as_ref());
        sql.extend_from_slice(b" IS NOT NULL");
    }
    sql.extend_from_slice(b" MINUS SELECT /*+ ");
    sql.extend_from_slice(parent.hint);
    sql.extend_from_slice(b" */ ");
    push_validation_projection(&mut sql, parent);
    Ok(sql)
}

#[cfg(test)]
mod validation_query_tests {
    use super::*;
    use ValidationSide::{Child, Parent, Source};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Read {
        Table(ValidationSide, u64),
        Database(ValidationSide, u64),
        Key(i64),
    }

    #[derive(Default)]
    struct TestCatalog {
        reads: Vec<Read>,
        absent: Option<Read>,
        failed: Option<Read>,
        recycled: Option<Read>,
    }

    impl TestCatalog {
        fn record(&mut self, read: Read) -> Result<bool, i32> {
            self.reads.push(read);
            if self.failed == Some(read) {
                return Err(-1);
            }
            Ok(self.absent != Some(read))
        }
    }

    impl ValidationCatalog for TestCatalog {
        type Error = i32;

        fn table(&mut self, side: ValidationSide, id: u64) -> Result<Option<ValidationTable>, i32> {
            let read = Read::Table(side, id);
            Ok(self.record(read)?.then_some(ValidationTable {
                database_id: id + 100,
                recycled: self.recycled == Some(read),
            }))
        }

        fn database(&mut self, side: ValidationSide, id: u64) -> Result<Option<bool>, i32> {
            let read = Read::Database(side, id);
            Ok(self.record(read)?.then_some(self.recycled == Some(read)))
        }

        fn foreign_key(&mut self, id: i64) -> Result<Option<ValidationEndpoints>, i32> {
            Ok(self.record(Read::Key(id))?.then_some(ValidationEndpoints { parent_id: 20, child_id: 30 }))
        }
    }

    #[test]
    fn resolves_tables_then_databases_with_distinct_missing_diagnostics() {
        use Read::*;
        use ValidationCatalogError::*;
        let reads = [
            Table(Source, 20), Database(Source, 120), Key(9), Table(Parent, 20),
            Table(Child, 30), Database(Child, 130), Database(Parent, 120),
        ];
        let mut catalog = TestCatalog::default();
        assert_eq!(bind_validation_catalog(&mut catalog, 20, 9), Ok(()));
        assert_eq!(catalog.reads, reads);

        for (index, expected) in [
            TableUnavailable, TableUnavailable, ForeignKeyMissing, TableUnavailable,
            TableUnavailable, DatabaseMissing, DatabaseMissing,
        ].into_iter().enumerate() {
            let mut catalog = TestCatalog { absent: Some(reads[index]), ..TestCatalog::default() };
            assert_eq!(bind_validation_catalog(&mut catalog, 20, 9), Err(expected));
            assert_eq!(catalog.reads, reads[..=index]);
        }
        let mut catalog = TestCatalog { failed: Some(Table(Parent, 20)), ..TestCatalog::default() };
        assert_eq!(bind_validation_catalog(&mut catalog, 20, 9), Err(Catalog(-1)));
        assert_eq!(catalog.reads, reads[..4]);
    }

    #[test]
    fn checks_source_recycling_before_looking_up_its_foreign_key() {
        for (recycled, len) in [(Read::Table(Source, 20), 1), (Read::Database(Source, 120), 2)] {
            let mut catalog = TestCatalog { recycled: Some(recycled), ..TestCatalog::default() };
            assert_eq!(
                bind_validation_catalog(&mut catalog, 20, 9),
                Err(ValidationCatalogError::TableUnavailable),
            );
            assert_eq!(catalog.reads.len(), len);
        }
        let mut catalog = TestCatalog { recycled: Some(Read::Database(Child, 130)), ..TestCatalog::default() };
        assert_eq!(bind_validation_catalog(&mut catalog, 20, 9), Ok(()));
    }

    #[test]
    fn validation_preserves_key_order_and_ignores_partial_null_child_keys() {
        let child = ValidationRelation {
            database: b"child_db", table: b"child rows", hint: b"CHILD_HINT", columns: &[b"f key".as_slice(), b"s key"],
        };
        let parent = ValidationRelation {
            database: b"parent_db", table: b"parent keys", hint: b"PARENT_HINT", columns: &[b"first key".as_slice(), b"second key"],
        };
        let sql = foreign_key_validation_query(&child, &parent).unwrap();
        assert_eq!(sql, b"SELECT /*+ CHILD_HINT */\x60f key\x60, \x60s key\x60 FROM \x60child_db\x60.\x60child rows\x60 WHERE \x60f key\x60 IS NOT NULL AND \x60s key\x60 IS NOT NULL MINUS SELECT /*+ PARENT_HINT */ \x60first key\x60, \x60second key\x60 FROM \x60parent_db\x60.\x60parent keys\x60");
    }
}

#[cfg(test)]
mod validation_publication_tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Step {
        Prepare,
        Timeout,
        BeforeUpdate,
        MarkValidated,
        Refresh,
        PublishNamed,
        PublishHidden,
    }

    struct TestPublisher {
        count: usize,
        fail_at: Option<Step>,
        steps: Vec<Step>,
    }

    impl TestPublisher {
        fn record(&mut self, step: Step) -> Result<(), Step> {
            self.steps.push(step);
            if self.fail_at == Some(step) { Err(step) } else { Ok(()) }
        }
    }

    impl ValidationPublisher for TestPublisher {
        type Error = Step;

        fn prepare(&mut self) -> Result<usize, Step> {
            self.record(Step::Prepare)?;
            Ok(self.count)
        }

        fn prepare_timeout(&mut self) -> Result<(), Step> {
            self.record(Step::Timeout)
        }

        fn before_update(&mut self) {
            self.steps.push(Step::BeforeUpdate);
        }

        fn mark_validated(&mut self) {
            self.steps.push(Step::MarkValidated);
        }

        fn refresh_table_name(&mut self) -> Result<(), Step> {
            self.record(Step::Refresh)
        }

        fn publish_named(&mut self) -> Result<(), Step> {
            self.record(Step::PublishNamed)
        }

        fn publish_hidden(&mut self) -> Result<(), Step> {
            self.record(Step::PublishHidden)
        }
    }

    #[test]
    fn publishes_validated_state_by_name_or_hidden_table_id() {
        use Step::*;
        for (hidden, route) in [(false, &[Refresh, PublishNamed][..]), (true, &[PublishHidden][..])] {
            let mut publisher = TestPublisher { count: 1, fail_at: None, steps: Vec::new() };
            assert_eq!(publish_validation(&mut publisher, hidden), Ok(()));
            assert_eq!(publisher.steps, [&[Prepare, Timeout, BeforeUpdate, MarkValidated], route].concat());
        }
    }

    #[test]
    fn invalid_keys_and_failed_operations_do_not_publish_state() {
        use Step::*;
        use ValidationPublicationError::*;
        for count in [0, 2] {
            let mut publisher = TestPublisher { count, fail_at: None, steps: Vec::new() };
            assert_eq!(publish_validation(&mut publisher, false), Err(InvalidKeyCount));
            assert_eq!(publisher.steps, [Prepare]);
        }
        let named = [Prepare, Timeout, BeforeUpdate, MarkValidated, Refresh, PublishNamed];
        for index in [0, 1, 4, 5] {
            let mut publisher = TestPublisher { count: 1, fail_at: Some(named[index]), steps: Vec::new() };
            assert_eq!(publish_validation(&mut publisher, false), Err(Service(named[index])));
            assert_eq!(publisher.steps, named[..=index]);
        }
        let mut publisher = TestPublisher { count: 1, fail_at: Some(PublishHidden), steps: Vec::new() };
        assert_eq!(publish_validation(&mut publisher, true), Err(Service(PublishHidden)));
        assert_eq!(publisher.steps, [Prepare, Timeout, BeforeUpdate, MarkValidated, PublishHidden]);
    }
}
