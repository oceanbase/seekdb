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
//! MySQL diagnostics derived from the shared error definitions at build time.

use sql_session::native_client::{NativeConnectionCode as Code, NativeConnectionResult as Reply};

pub(crate) struct WireDiagnostic {
    pub(crate) number: u16,
    pub(crate) state: &'static [u8; 5],
    pub(crate) message: &'static [u8],
}

include!(env!("SQL_WIRE_DIAGNOSTICS"));

pub(crate) fn queue_full_code() -> i32 {
    codes::OB_WAITQUEUE_TIMEOUT
}

pub(crate) fn native_result_code(result: &Reply) -> i32 {
    use codes::*;
    match result.code {
        Code::Ok => OB_SUCCESS,
        Code::AccessDenied => OB_ERR_NO_DB_PRIVILEGE,
        Code::UnknownDatabase => OB_ERR_BAD_DATABASE,
        Code::CatalogChanged => OB_SCHEMA_EAGAIN,
        Code::Syntax => OB_ERR_PARSE_SQL,
        Code::Unsupported => OB_NOT_SUPPORTED,
        Code::NoDatabase => OB_ERR_NO_DB_SELECTED,
        Code::UnknownTable => OB_TABLE_NOT_EXIST,
        Code::UnknownColumn => OB_ERR_BAD_FIELD_ERROR,
        Code::LoginDenied => OB_PASSWORD_WRONG,
        Code::AccountLocked => OB_ERR_USER_IS_LOCKED,
        Code::PeerDenied => OB_ERR_NO_PRIVILEGE,
        Code::PasswordExpired => OB_ERR_MUST_CHANGE_PASSWORD,
        Code::TableAccessDenied => OB_ERR_NO_TABLE_PRIVILEGE,
        Code::OutOfRange => OB_DATA_OUT_OF_RANGE,
        Code::NullKey => OB_BAD_NULL_ERROR,
        Code::TooManyStatements => OB_ERR_TOO_MANY_PS,
        Code::UnknownStatement => OB_EER_UNKNOWN_STMT_HANDLER,
        Code::MalformedExecute => OB_ERR_MALFORMED_PS_PACKET,
        Code::ResultTooLarge => OB_ERR_NET_PACKET_TOO_LARGE,
        Code::Engine => result.engine_error,
        _ => OB_ERR_UNEXPECTED,
    }
}

pub(crate) fn wire_diagnostic(result: &Reply) -> WireDiagnostic {
    if result.code == Code::WriteConflict {
        return WireDiagnostic {
            number: 1213,
            state: b"40001",
            message: b"Write conflict; try restarting transaction",
        };
    }
    let code = native_result_code(result);
    lookup(code).unwrap_or_else(|| WireDiagnostic {
        number: u16::try_from(code.unsigned_abs()).unwrap_or(1105),
        state: b"HY000",
        message: b"Unknown error",
    })
}
