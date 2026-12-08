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

use crate::IntegerOperation;

#[cxx::bridge(namespace = "oceanbase::sql::scalar")]
mod ffi {
    enum DecimalDeclarationStatus {
        Valid,
        PrecisionTooLarge,
        ScaleTooLarge,
        ScaleExceedsPrecision,
    }

    struct DecimalDeclaration {
        status: DecimalDeclarationStatus,
        precision: u8,
        scale: u8,
    }

    extern "Rust" {
        fn declare_decimal(precision: u64, scale: u64) -> DecimalDeclaration;
        fn add_signed(left: i64, right: i64, output: &mut i64) -> bool;
        fn add_unsigned(left: u64, right: u64, output: &mut u64) -> bool;
    }
}

fn declare_decimal(precision: u64, scale: u64) -> ffi::DecimalDeclaration {
    use ffi::DecimalDeclarationStatus as Status;
    use sql_decimal::DeclarationError;
    match sql_decimal::DecimalType::declare(precision, scale) {
        Ok(ty) => ffi::DecimalDeclaration {
            status: Status::Valid,
            precision: ty.precision(),
            scale: ty.scale(),
        },
        Err(error) => ffi::DecimalDeclaration {
            status: match error {
                DeclarationError::PrecisionTooLarge => Status::PrecisionTooLarge,
                DeclarationError::ScaleTooLarge => Status::ScaleTooLarge,
                DeclarationError::ScaleExceedsPrecision => Status::ScaleExceedsPrecision,
            },
            precision: 0,
            scale: 0,
        },
    }
}

fn add_signed(left: i64, right: i64, output: &mut i64) -> bool {
    if let Some(value) = IntegerOperation::Add.checked_signed(left, right) {
        *output = value;
        true
    } else {
        false
    }
}

fn add_unsigned(left: u64, right: u64, output: &mut u64) -> bool {
    if let Some(value) = IntegerOperation::Add.checked_unsigned(left, right) {
        *output = value;
        true
    } else {
        false
    }
}
