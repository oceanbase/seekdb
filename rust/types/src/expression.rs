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

//! Logical SQL types shared by binders and scalar execution.

//! Function identities shared by binding and execution.

#[derive(Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum NumericFunction {
    Abs,
    Sign,
    Ceil,
    Ceiling,
    Floor,
    Sqrt,
    Exp,
    Log2,
    Log10,
    Sin,
    Cos,
    Tan,
    Cot,
    Asin,
    Acos,
    Atan,
    Atan2,
    Degrees,
    Radians,
    Pi,
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum StringLengthKind {
    Bytes,
    Characters,
    Bits,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StringIntegerFunction {
    Locate,
    Instr,
    Position,
    FindInSet,
    Field,
    Compare,
    Ascii,
    Ord,
    Coercibility,
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum StringEditFunction {
    Replace,
    Insert,
    Repeat,
    Space,
    LeftPad,
    RightPad,
    Left,
    Right,
    Reverse,
    Substring,
    SubstringIndex,
    Elt,
    MakeSet,
    ExportSet,
    Hex,
    Unhex,
    ConvertBase,
    ToBase64,
    FromBase64,
    Charset,
    CollationName,
    CharacterCodes,
    ConvertCharset,
    WeightString,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TrimFunction {
    Trim,
    Left,
    Right,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum JsonDocumentFunction {
    Valid,
    Length,
    Type,
    Extract,
    Unquote,
    Set,
    Insert,
    Replace,
    Remove,
    Contains,
    ContainsPath,
    Keys,
    Overlaps,
    MemberOf,
    Array,
    Object,
    ArrayAppend,
    ArrayInsert,
    Depth,
    StorageSize,
    StorageFree,
    Pretty,
    Quote,
    Merge,
    MergePatch,
    MergePreserve,
    Search,
    Query,
    Value,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Hash)]
#[repr(u8)]
pub enum CollationCoercibility {
    Explicit = 0,
    None = 1,
    Implicit = 2,
    SystemConstant = 3,
    Coercible = 4,
    Numeric = 5,
    Ignorable = 6,
    Invalid = 7,
}

impl TryFrom<u8> for CollationCoercibility {
    type Error = ();

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Ok(match value {
            0 => Self::Explicit,
            1 => Self::None,
            2 => Self::Implicit,
            3 => Self::SystemConstant,
            4 => Self::Coercible,
            5 => Self::Numeric,
            6 => Self::Ignorable,
            7 => Self::Invalid,
            _ => return Err(()),
        })
    }
}
