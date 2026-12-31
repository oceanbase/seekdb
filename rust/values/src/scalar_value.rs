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

//! Owned scalar payloads. SQL declarations belong to the surrounding layout
//! or expression and are borrowed only when an operation needs them.

use crate::scalar_value_view::ByteStorage;
use crate::{Decimal, Error, ScalarValueView, Truth};
use charset::TextCollation;
use sql_types::{IntegerWidth, Oid, SqlType};
use std::{borrow::Cow, sync::Arc};

const INLINE_BYTE_CAPACITY: usize = 14;

#[derive(Clone, Debug)]
pub struct ScalarValue(Repr);

impl PartialEq for ScalarValue {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Repr::StoredBytes(..), _) | (_, Repr::StoredBytes(..)) => self.as_bytes() == other.as_bytes(),
            _ => self.0 == other.0,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
#[repr(u8)]
enum Repr {
    Null,
    Signed(i64),
    Float32(f32),
    Float64(f64),
    NamedEnum(Oid),
    Decimal(Arc<Decimal>),
    InlineBytes {
        len: u8,
        bytes: [u8; INLINE_BYTE_CAPACITY],
    },
    SharedBytes(Arc<[u8]>),
    TypedBytes(Arc<(ValueLayout, Arc<[u8]>)>),
    StoredBytes(ByteStorage, Arc<[u8]>),
}

/// Runtime type information for polymorphic values whose static column
/// declaration cannot identify the individual fields or array elements.
#[derive(Clone, Debug, PartialEq)]
enum ValueLayout {
    Record(SqlType),
    // Keep deferred descriptors off the ordinary scalar and record paths.
    ForwardedRecord(Box<ForwardedRecord>),
    NamedRecord(crate::record::Descriptor),
    PriorLayout(crate::record::LayoutChange),
    Array(Oid),
    EmptyVector,
    RecordArray(Vec<SqlType>),
}

#[derive(Clone, Debug, PartialEq)]
struct ForwardedRecord {
    ty: Option<SqlType>,
    nested: Box<[crate::record::FieldDescriptor]>,
}

impl ForwardedRecord {
    fn retained_bytes(&self) -> usize {
        let mut bytes = size_of::<Self>()
            .saturating_add(self.ty.as_ref().map_or(0, SqlType::record_heap_bytes))
            .saturating_add(size_of_val(&*self.nested));
        for field in &self.nested {
            bytes = bytes.saturating_add(field.path.capacity().saturating_mul(size_of::<usize>()));
            bytes = bytes.saturating_add(2 * size_of::<usize>());
            match &field.layout {
                crate::record::FieldLayout::Row(descriptor) => {
                    bytes = bytes.saturating_add(size_of_val(&*descriptor.slots));
                    for (name, ty) in descriptor.slots.iter().flatten() {
                        bytes = bytes.saturating_add(name.capacity())
                            .saturating_add(ty.record_heap_bytes());
                    }
                }
                crate::record::FieldLayout::Array(types) => {
                    bytes = bytes.saturating_add(size_of_val(&**types));
                    for ty in types.iter() {
                        bytes = bytes.saturating_add(ty.record_heap_bytes());
                    }
                }
            }
        }
        bytes
    }
}

impl ScalarValue {
    pub const NULL: Self = Self(Repr::Null);

    pub const fn smallint(value: i16) -> Self {
        Self::bigint(value as i64)
    }

    pub const fn integer(value: i32) -> Self {
        Self::bigint(value as i64)
    }

    pub const fn bigint(value: i64) -> Self {
        Self(Repr::Signed(value))
    }

    pub const fn boolean(value: bool) -> Self {
        Self::bigint(value as i64)
    }

    pub const fn float(value: f32) -> Self {
        Self(Repr::Float32(value))
    }

    pub const fn double(value: f64) -> Self {
        Self(Repr::Float64(value))
    }

    pub fn signed_integer(width: IntegerWidth, value: i64) -> Result<Self, Error> {
        let declaration = SqlType::integer(width).ok_or(Error::TypeMismatch)?;
        Ok(ScalarValueView::signed_with_type(&declaration, value)?.into_owned())
    }

    /// Stable identity for equality keys. Member OIDs do not encode rank.
    pub fn enum_member(&self) -> Option<Oid> {
        match self.0 {
            Repr::NamedEnum(member) => Some(member),
            _ => None,
        }
    }

    pub fn named_enum(declaration: &SqlType, member: Oid) -> Result<Self, Error> {
        Ok(ScalarValueView::named_enum(declaration, member)?.into_owned())
    }

    /// Construct a decimal with the default SQL precision and scale limits.
    pub fn decimal(value: Decimal) -> Result<Self, Error> {
        Self::decimal_with_type(&Oid::NUMERIC.sql_type(), value)
    }

    pub fn decimal_with_type(declaration: &SqlType, value: Decimal) -> Result<Self, Error> {
        Self::validate_decimal(declaration, &value)?;
        Ok(Self(Repr::Decimal(Arc::new(value))))
    }

    fn validate_decimal(declaration: &SqlType, value: &Decimal) -> Result<(), Error> {
        let fits = if !value.is_finite() {
            declaration.is_dynamic_numeric() || (declaration.is_decimal() && value.is_nan())
        } else if declaration.is_dynamic_numeric() {
            // Dynamic NUMERIC values are range-checked when the coefficient
            // is constructed. A fixed declaration has a separate limit.
            value.scale() <= crate::decimal::MAX_SCALE
        } else {
            value.fits(declaration)
        };
        fits.then_some(()).ok_or(Error::TypeMismatch)
    }

    /// Retain a byte payload. The caller supplies its SQL meaning.
    pub fn binary(bytes: Arc<[u8]>) -> Self {
        if bytes.len() <= INLINE_BYTE_CAPACITY {
            Self::copy_bytes(&bytes)
        } else {
            Self(Repr::SharedBytes(bytes))
        }
    }

    pub fn text(
        bytes: Arc<[u8]>,
        collation: TextCollation,
    ) -> Result<Self, charset::EncodingError> {
        collation.charset().validate(&bytes)?;
        Ok(Self::binary(bytes))
    }

    /// Validate already converted bytes. Padding and truncation belong to assignment.
    pub(crate) fn validate_bytes(declaration: &SqlType, bytes: &[u8]) -> Result<(), Error> {
        // Catalog "char" shares byte storage and C ordering with text,
        // but its payload can be any single byte, including 0 and 0xff.
        if declaration.oid() == Oid::CHAR {
            return (bytes.len() == 1).then_some(()).ok_or(Error::TypeMismatch);
        }
        if matches!(declaration.oid(), Oid::BIT | Oid::VARBIT)
            && !bytes.iter().all(|b| matches!(b, b'0' | b'1')) {
            return Err(Error::TypeMismatch);
        }
        if matches!(declaration.oid(), Oid::UUID | Oid::MACADDR | Oid::MACADDR8)
            && bytes.len() != declaration.oid().len_bytes() as usize {
            return Err(Error::TypeMismatch);
        }
        if declaration
            .max_bytes()
            .is_some_and(|limit| bytes.len() > limit as usize)
        {
            return Err(Error::TypeMismatch);
        }
        if let Some(collation) = declaration.text_collation() {
            let charset = collation.charset();
            if let Some(limit) = declaration.max_chars() {
                let count = charset.char_count(bytes).map_err(|_| Error::TypeMismatch)?;
                return (count <= limit as usize)
                    .then_some(())
                    .ok_or(Error::TypeMismatch);
            }
            return charset.validate(bytes).map_err(|_| Error::TypeMismatch);
        }
        declaration
            .is_binary_string()
            .then_some(())
            .ok_or(Error::TypeMismatch)
    }

    pub fn from_bytes(declaration: &SqlType, bytes: &[u8]) -> Result<Self, Error> {
        Self::validate_bytes(declaration, bytes)?;
        Ok(Self::copy_bytes(bytes))
    }

    pub fn bytes(declaration: &SqlType, bytes: Arc<[u8]>) -> Result<Self, Error> {
        Self::validate_bytes(declaration, &bytes)?;
        Ok(Self::binary(bytes))
    }

    fn copy_bytes(value: &[u8]) -> Self {
        if value.len() > INLINE_BYTE_CAPACITY {
            return Self(Repr::SharedBytes(value.into()));
        }
        let mut bytes = [0; INLINE_BYTE_CAPACITY];
        bytes[..value.len()].copy_from_slice(value);
        Self(Repr::InlineBytes {
            len: value.len() as u8,
            bytes,
        })
    }

    pub fn stored_bytes(declaration: &SqlType, data: Arc<[u8]>, size: usize, pglz: bool) -> Result<Self, Error> {
        Self::validate_bytes(declaration, &data)?;
        let size = i32::try_from(size).map_err(|_| Error::InvalidRow)?;
        let storage = ByteStorage(if pglz { -size } else { size });
        Ok(Self(Repr::StoredBytes(storage, data)))
    }

    pub fn stored_size(&self) -> Option<usize> {
        match &self.0 {
            Repr::StoredBytes(storage, _) => Some(storage.0.unsigned_abs() as usize),
            _ => None,
        }
    }

    pub fn is_pglz(&self) -> bool {
        matches!(&self.0, Repr::StoredBytes(storage, _) if storage.0 < 0)
    }

    /// Carry the concrete descriptor when a column combines several row layouts.
    pub fn with_record_type(self, ty: &SqlType) -> Result<Self, Error> {
        if self.is_null() || ty.record_fields().is_none_or(|fields| fields.is_empty()) {
            return Ok(self);
        }
        // A polymorphic expression (for example CASE with different row
        // shapes) supplies a concrete outer type. Its selected value still
        // owns the original descriptors of any nested records.
        if !self.nested_records().is_empty() {
            let nested = self.nested_records().into();
            return self.forwarded_record(Some(ty.clone()), nested);
        }
        Ok(Self::record(self.into_bytes()?, ty.clone()))
    }

    /// A constructed row knows its exact shape, even when it has zero
    /// columns. An empty *static* descriptor in with_record_type instead
    /// means the concrete shape is determined by the value.
    pub fn record(bytes: Arc<[u8]>, layout: SqlType) -> Self {
        debug_assert!(layout.record_fields().is_some());
        Self(Repr::TypedBytes(Arc::new((ValueLayout::Record(layout), bytes))))
    }

    pub fn with_prior_layout(self, change: crate::record::LayoutChange) -> Result<Self, Error> {
        Ok(Self(Repr::TypedBytes(Arc::new((ValueLayout::PriorLayout(change), self.into_bytes()?)))))
    }

    pub fn prior_layout(&self) -> Option<crate::record::LayoutChange> {
        let Repr::TypedBytes(data) = &self.0 else { return None };
        match data.0 {
            ValueLayout::PriorLayout(change) => Some(change),
            _ => None,
        }
    }

    pub fn with_named_record(self, layout: crate::record::Descriptor) -> Result<Self, Error> {
        if self.is_null() {
            return Ok(self);
        }
        let bytes = self.into_bytes()?;
        Ok(Self(Repr::TypedBytes(Arc::new((
            ValueLayout::NamedRecord(layout),
            bytes,
        )))))
    }

    pub fn named_record(&self) -> Option<&crate::record::Descriptor> {
        let Repr::TypedBytes(data) = &self.0 else {
            return None;
        };
        match &data.0 {
            ValueLayout::NamedRecord(descriptor) => Some(descriptor),
            _ => None,
        }
    }

    /// A direct parameter projection can forward a row without reading
    /// any field. Carry the original named descriptors to its consumer.
    pub fn with_nested_records(
        self,
        nested: Box<[crate::record::FieldDescriptor]>,
    ) -> Result<Self, Error> {
        // An enclosing ROW can get its own descriptor from the output column.
        let ty = self.record_type().cloned();
        self.forwarded_record(ty, nested)
    }

    fn forwarded_record(
        self,
        ty: Option<SqlType>,
        nested: Box<[crate::record::FieldDescriptor]>,
    ) -> Result<Self, Error> {
        Ok(Self::record_bytes(self.into_bytes()?, ty, nested))
    }

    fn record_bytes(
        bytes: Arc<[u8]>,
        ty: Option<SqlType>,
        nested: Box<[crate::record::FieldDescriptor]>,
    ) -> Self {
        let layout = ValueLayout::ForwardedRecord(Box::new(ForwardedRecord { ty, nested }));
        Self(Repr::TypedBytes(Arc::new((layout, bytes))))
    }

    /// Output and comparison consume row contents. Plain forwarding,
    /// NULL tests and type inspection only need the unexpanded value.
    pub fn output_view<'a>(&'a self, declaration: &'a SqlType) -> Result<ScalarValueView<'a>, Error> {
        self.check_record_output()?;
        self.view(declaration)
    }

    pub fn check_record_output(&self) -> Result<(), Error> {
        if self.nested_records().iter().any(|field| field.version_mismatch) {
            return Err(Error::DatumVersionMismatch);
        }
        Ok(())
    }

    pub fn nested_records(&self) -> &[crate::record::FieldDescriptor] {
        if let Repr::TypedBytes(row) = &self.0 {
            if let ValueLayout::ForwardedRecord(record) = &row.0 {
                return &record.nested;
            }
        }
        &[]
    }

    pub fn record_type(&self) -> Option<&SqlType> {
        match &self.0 {
            Repr::TypedBytes(row) => match &row.0 {
                ValueLayout::Record(ty) => Some(ty),
                ValueLayout::ForwardedRecord(record) => record.ty.as_ref(),
                _ => None,
            },
            _ => None,
        }
    }

    /// A zero-length vector and a dimensionless array share the text "{}".
    pub fn empty_vector() -> Self {
        Self(Repr::TypedBytes(Arc::new((ValueLayout::EmptyVector, Arc::from(&b"{}"[..])))))
    }

    pub fn is_empty_vector(&self) -> bool {
        matches!(&self.0, Repr::TypedBytes(data) if matches!(data.0, ValueLayout::EmptyVector))
    }

    pub fn polymorphic_array(bytes: Arc<[u8]>, oid: Oid) -> Self {
        Self(Repr::TypedBytes(Arc::new((ValueLayout::Array(oid), bytes))))
    }

    pub fn array_type(&self) -> Option<Oid> {
        let Repr::TypedBytes(data) = &self.0 else { return None };
        match data.0 {
            ValueLayout::Array(oid) => Some(oid),
            _ => None,
        }
    }

    pub fn record_array(bytes: Arc<[u8]>, layouts: Vec<SqlType>) -> Self {
        Self(Repr::TypedBytes(Arc::new((ValueLayout::RecordArray(layouts), bytes))))
    }

    fn array_descriptor(types: Arc<[SqlType]>) -> crate::record::FieldDescriptor {
        crate::record::FieldDescriptor {
            path: Vec::new(),
            layout: crate::record::FieldLayout::Array(types),
            version_mismatch: false,
        }
    }

    pub fn nested_record_array(
        bytes: Arc<[u8]>, layouts: Vec<SqlType>, mut nested: Vec<crate::record::FieldDescriptor>,
    ) -> Self {
        if nested.is_empty() {
            return Self::record_array(bytes, layouts);
        }
        nested.push(Self::array_descriptor(layouts.into()));
        Self::record_bytes(bytes, None, nested.into_boxed_slice())
    }

    /// Standalone arrays, including recursive traversal keys, only retain
    /// their element types. Materialize the root path when visiting fields.
    pub fn record_layouts(&self) -> Cow<'_, [crate::record::FieldDescriptor]> {
        if let Repr::TypedBytes(data) = &self.0 {
            if let ValueLayout::RecordArray(types) = &data.0 {
                return Cow::Owned(vec![Self::array_descriptor(types.as_slice().into())]);
            }
        }
        Cow::Borrowed(self.nested_records())
    }

    pub fn record_array_types(&self) -> Option<&[SqlType]> {
        let Repr::TypedBytes(data) = &self.0 else { return None };
        match &data.0 {
            ValueLayout::RecordArray(types) => Some(types),
            ValueLayout::ForwardedRecord(record) => crate::record::FieldDescriptor::array_at(&record.nested, &[]),
            _ => None,
        }
    }

    pub fn into_bytes(self) -> Result<Arc<[u8]>, Error> {
        match self.0 {
            Repr::TypedBytes(row) => Ok(row.1.clone()),
            Repr::StoredBytes(_, bytes) | Repr::SharedBytes(bytes) => Ok(bytes),
            Repr::InlineBytes { len, bytes } => Ok(bytes[..len as usize].into()),
            _ => Err(Error::TypeMismatch),
        }
    }

    /// Conservative retained heap charge for blocking operators. Shared
    /// buffers are charged per retained value. Inline payloads cost no extra.
    pub fn retained_payload_bytes(&self) -> usize {
        const HEADER: usize = 2 * size_of::<usize>();
        match &self.0 {
            Repr::TypedBytes(row) => {
                let extra = match &row.0 {
                    ValueLayout::Record(ty) => ty.record_heap_bytes(),
                    ValueLayout::ForwardedRecord(record) => record.retained_bytes(),
                    ValueLayout::RecordArray(types) => types.capacity().saturating_mul(size_of::<SqlType>()),
                    _ => 0,
                };
                (2 * HEADER + size_of_val(&**row)).saturating_add(row.1.len()).saturating_add(extra)
            }
            Repr::StoredBytes(_, bytes) | Repr::SharedBytes(bytes) => HEADER.saturating_add(bytes.len()),
            // Unconstrained NUMERIC can exceed the fixed-precision allocation.
            Repr::Decimal(number) => {
                let words = number.coefficient().bits().div_ceil(64) as usize;
                HEADER + size_of::<Decimal>() + (words * 8).max(64)
            }
            _ => 0,
        }
    }

    #[inline]
    pub fn is_null(&self) -> bool {
        matches!(self.0, Repr::Null)
    }

    pub fn truth(&self) -> Result<Truth, Error> {
        Ok(match &self.0 {
            Repr::Null => Truth::Unknown,
            Repr::Signed(value) => Truth::from(*value != 0),
            Repr::Float32(value) => Truth::from(*value != 0.0),
            Repr::Float64(value) => Truth::from(*value != 0.0),
            Repr::Decimal(value) => Truth::from(!value.is_zero()),
            _ => return Err(Error::TypeMismatch),
        })
    }

    #[inline]
    pub fn as_i64(&self) -> Result<Option<i64>, Error> {
        match self.0 {
            Repr::Null => Ok(None),
            Repr::Signed(value) => Ok(Some(value)),
            _ => Err(Error::TypeMismatch),
        }
    }

    #[inline]
    pub fn as_bytes(&self) -> Result<Option<&[u8]>, Error> {
        match &self.0 {
            Repr::Null => Ok(None),
            Repr::InlineBytes { len, bytes } => Ok(Some(&bytes[..*len as usize])),
            Repr::TypedBytes(row) => Ok(Some(&row.1)),
            Repr::StoredBytes(_, bytes) | Repr::SharedBytes(bytes) => Ok(Some(bytes)),
            _ => Err(Error::TypeMismatch),
        }
    }

    pub fn as_float(&self) -> Result<Option<f64>, Error> {
        match &self.0 {
            Repr::Null => Ok(None),
            Repr::Float32(n) => Ok(Some((*n).into())),
            Repr::Float64(n) => Ok(Some(*n)),
            _ => Err(Error::TypeMismatch),
        }
    }

    pub fn as_decimal(&self) -> Result<Option<&Decimal>, Error> {
        match &self.0 {
            Repr::Null => Ok(None),
            Repr::Decimal(value) => Ok(Some(value)),
            _ => Err(Error::TypeMismatch),
        }
    }

    /// Borrow a payload from a slot with a resolved declaration. Ingestion and
    /// assignment validate text, decimal bounds and enum members before storing it.
    pub fn view<'a>(&'a self, declaration: &'a SqlType) -> Result<ScalarValueView<'a>, Error> {
        use ScalarValueView as V;
        let declaration = declaration.base_type();

        match &self.0 {
            Repr::Null => Ok(V::Null(declaration)),
            Repr::Signed(value) if declaration.is_integer() => Ok(V::Signed {
                value: *value,
                declaration,
            }),
            Repr::Float32(value) if declaration.is_f32() => Ok(V::float32(*value)),
            Repr::Float64(value) if declaration.is_f64() => Ok(V::float64(*value)),
            Repr::NamedEnum(member) if declaration.is_named_enum() => Ok(V::NamedEnum {
                member: *member,
                declaration,
            }),
            Repr::Decimal(value) if declaration.is_decimal() => {
                Ok(V::Decimal { value, declaration })
            }
            Repr::InlineBytes { len, bytes } => V::from_bytes(declaration, &bytes[..*len as usize], ByteStorage::default()),
            Repr::StoredBytes(storage, data) => V::from_bytes(declaration, data, *storage),
            Repr::TypedBytes(row) => V::from_bytes(declaration, &row.1, ByteStorage::default()),
            Repr::SharedBytes(bytes) => V::from_bytes(declaration, bytes, ByteStorage::default()),
            _ => Err(Error::TypeMismatch),
        }
    }

    /// Check an evaluated payload against the destination declaration.
    pub fn validate_type(&self, declaration: &SqlType) -> Result<(), Error> {
        let declaration = declaration.base_type();
        match &self.0 {
            Repr::Signed(value) => {
                ScalarValueView::signed_with_type(declaration, *value).map(|_| ())
            }
            Repr::NamedEnum(member) => {
                ScalarValueView::named_enum(declaration, *member).map(|_| ())
            }
            Repr::Decimal(value) => Self::validate_decimal(declaration, value),
            Repr::InlineBytes { len, bytes } => {
                Self::validate_bytes(declaration, &bytes[..*len as usize])
            }
            Repr::TypedBytes(row) => Self::validate_bytes(declaration, &row.1),
            Repr::StoredBytes(_, bytes) | Repr::SharedBytes(bytes) => Self::validate_bytes(declaration, bytes),
            _ => self.view(declaration).map(|_| ()),
        }
    }

    /// Validate a payload while transferring its ownership to the caller.
    pub fn with_type(self, declaration: &SqlType) -> Result<Self, Error> {
        self.validate_type(declaration)?;
        Ok(self)
    }
}

impl ScalarValueView<'_> {
    /// Retain the payload independently of the declaration and source row.
    pub fn into_owned(self) -> ScalarValue {
        match self {
            Self::Null(_) => ScalarValue::NULL,
            Self::Signed { value, .. } => ScalarValue::bigint(value),
            Self::Float32 { value } => ScalarValue::float(value),
            Self::Float64 { value } => ScalarValue::double(value),
            Self::NamedEnum { member, .. } => ScalarValue(Repr::NamedEnum(member)),
            Self::Decimal { value, .. } => ScalarValue(Repr::Decimal(Arc::new(value.clone()))),
            Self::Text { storage, bytes, .. } | Self::Binary { storage, bytes, .. } => {
                if storage.0 == 0 {
                    ScalarValue::copy_bytes(bytes)
                } else {
                    ScalarValue(Repr::StoredBytes(storage, bytes.into()))
                }
            }
        }
    }
}
