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

use super::*;
use sql_session::SessionState;
use std::{borrow::Cow, cell::Cell};

#[test]
fn pg_typeof_observes_each_call_site_even_for_null() {
    for (source, argument) in [
        (Oid::INT4, ScalarValue::NULL),
        (Oid::UNKNOWN, text("x")),
        (Oid::TEXT, text("x")),
    ] {
        let mut call = description(procedure::PG_TYPEOF);
        call.argument_types[0] = source.sql_type();
        let info = FunctionManager::prepare(call).unwrap();
        with_context(|context| {
            assert_eq!(
                info.invoke(&[argument], &context),
                Ok(ScalarValue::bigint(source.into()))
            )
        });
    }
}

#[test]
fn regtype_output_uses_registered_names_and_preserves_unknown_object_numbers() {
    for (oid, expected) in [
        (Oid::INVALID, "-"),
        (Oid::INT4, "integer"),
        (Oid(987654321), "987654321"),
    ] {
        with_context(|context| {
            let value = ScalarValue::bigint(oid.into());
            assert_eq!(
                convert_value(
                    &context,
                    value,
                    &Oid::REGTYPE.sql_type(),
                    &Oid::TEXT.sql_type()
                ),
                Ok(text(expected))
            );
        });
    }
}

#[test]
fn the_same_prepared_calls_see_only_their_own_execution_attempt() {
    let backend = prepare(procedure::PG_BACKEND_PID);
    let read = prepare(procedure::CURRENT_SETTING);
    let write = prepare(procedure::SET_CONFIG);
    let mut state = SessionState::new(1234);
    state.register_backend(1234, "original");
    let key = text("application_name");
    with_context(|context| {
        {
            let session = state.begin_statement();
            let first = FunctionContext {
                session: &session,
                ..context
            };
            assert_eq!(backend.invoke(&[], &first), Ok(ScalarValue::integer(1234)));
            let staged = [key.clone(), text("changed"), ScalarValue::boolean(false)];
            assert_eq!(write.invoke(&staged, &first), Ok(text("changed")));
            assert_eq!(
                read.invoke(std::slice::from_ref(&key), &first),
                Ok(text("changed"))
            );
            assert_ne!(backend.invoke(&[], &context), backend.invoke(&[], &first));
            assert_eq!(
                read.invoke(std::slice::from_ref(&key), &context),
                Ok(text(""))
            );
        }
        let retry = state.begin_statement();
        let second = FunctionContext {
            session: &retry,
            ..context
        };
        assert_eq!(
            read.invoke(std::slice::from_ref(&key), &second),
            Ok(text("original"))
        );
        assert_eq!(
            write.invoke(&[key, ScalarValue::NULL, ScalarValue::NULL], &second),
            Ok(text(""))
        );
    });
    let missing = text("missing.name");
    assert_eq!(
        invoke(procedure::CURRENT_SETTING, std::slice::from_ref(&missing)),
        Err(FunctionError::UnknownSetting)
    );
    assert_eq!(
        invoke(
            procedure::CURRENT_SETTING_MISSING_OK,
            &[missing, ScalarValue::boolean(true)]
        ),
        Ok(ScalarValue::NULL)
    );
}

#[test]
fn output_requests_catalog_labels_only_for_non_null_regproc_values() {
    #[derive(Default)]
    struct Services {
        labels: Cell<usize>,
        namespace: Cell<usize>,
    }
    impl ExecutionServices for Services {
        fn creation_namespace(&self) -> Result<Option<&str>, FunctionError> {
            self.namespace.set(self.namespace.get() + 1);
            Ok(None)
        }
        fn client_is_blocked_by(&self, client: u32, owners: &[u32]) -> Result<bool, FunctionError> {
            Ok(client == 3 && owners == [1, 2])
        }
        fn procedure_label(&self, oid: Oid) -> Result<Cow<'_, str>, FunctionError> {
            self.labels.set(self.labels.get() + 1);
            if oid == procedure::INT4EQ {
                Ok(Cow::Borrowed("int4eq"))
            } else {
                Err(FunctionError::Service)
            }
        }
    }
    let services = Services::default();
    with_context(|context| {
        let context = FunctionContext {
            services: &services,
            ..context
        };
        let mut call = description(procedure::CONCAT);
        call.argument_types[0] = Oid::REGPROC.sql_type();
        let concat = FunctionManager::prepare(call).unwrap();
        assert_eq!(concat.invoke(&[ScalarValue::NULL], &context), Ok(text("")));
        assert_eq!(
            prepare(procedure::LOWER).invoke(&[text("A")], &context),
            Ok(text("a"))
        );
        assert_eq!(services.labels.get(), 0);
        assert_eq!(services.namespace.get(), 0);
        assert_eq!(
            prepare(procedure::CURRENT_SCHEMA).invoke(&[], &context),
            Ok(ScalarValue::NULL)
        );
        assert_eq!(services.namespace.get(), 1);
        let value = ScalarValue::bigint(procedure::INT4EQ.into());
        assert_eq!(
            concat.invoke(std::slice::from_ref(&value), &context),
            Ok(text("int4eq"))
        );
        assert_eq!(
            convert_value(
                &context,
                value,
                &Oid::REGPROC.sql_type(),
                &Oid::TEXT.sql_type()
            ),
            Ok(text("int4eq"))
        );
        assert_eq!(services.labels.get(), 2);
        assert_eq!(
            concat.invoke(&[ScalarValue::bigint(0)], &context),
            Err(FunctionError::Service)
        );

        let blocked = prepare(procedure::PG_ISOLATION_TEST_SESSION_IS_BLOCKED);
        let arguments = [ScalarValue::integer(3), text("{1,2}")];
        assert_eq!(
            blocked.invoke(&arguments, &context),
            Ok(ScalarValue::boolean(true))
        );
    });
}

#[test]
fn charset_and_collation_distinguish_untyped_null_from_literals_and_typed_nulls() {
    for (source, value, charset, collation) in [
        (
            Oid::UNKNOWN,
            ScalarValue::NULL,
            ScalarValue::NULL,
            text("binary"),
        ),
        (Oid::UNKNOWN, text("😀"), text("utf8mb4"), text("C")),
        (Oid::TEXT, ScalarValue::NULL, text("utf8mb4"), text("C")),
        (
            Oid::BYTEA,
            ScalarValue::binary([255].into()),
            ScalarValue::NULL,
            text("binary"),
        ),
    ] {
        for (function, expected) in [
            (procedure::CHARSET, charset),
            (procedure::COLLATION, collation),
        ] {
            let mut call = description(function);
            call.argument_types[0] = source.sql_type();
            let info = FunctionManager::prepare(call).unwrap();
            with_context(|context| {
                assert_eq!(
                    info.invoke(std::slice::from_ref(&value), &context),
                    Ok(expected)
                );
            });
        }
    }
}
