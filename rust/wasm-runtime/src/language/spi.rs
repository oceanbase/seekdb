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

//! Each callback temporarily returns control to the suspended guest. A plan
//! being consumed is removed from the table until the receiver returns.
use super::*;
use driver::done;
use sql_types::{SqlType, query::NameConflict};
use std::cell::RefCell;
use values::ScalarValue;

struct ParametersProxy<'b, 'a, 't> {
    driver: RefCell<&'b mut Driver<'a, 't>>,
    mode: Conflict,
}
impl ParametersProxy<'_, '_, '_> {
    fn lookup<T: serde::de::DeserializeOwned>(&self, request: Callback) -> Option<T> {
        let mut driver = self.driver.borrow_mut();
        driver.callback(request).unwrap_or_else(|error| {
            driver.binding_failed(error);
            None
        })
    }
}
impl Parameters for ParametersProxy<'_, '_, '_> {
    fn conflict(&self) -> NameConflict<'_> {
        match &self.mode {
            Conflict::Column => NameConflict::PreferColumn,
            Conflict::Parameter => NameConflict::PreferParameter,
            Conflict::Error(detail) => NameConflict::Error(detail),
        }
    }
    fn record_fields(&self, n: &str) -> Option<Vec<String>> {
        self.lookup(Callback::Fields(n.into()))
    }
    fn resolve(&mut self, p: &[&str]) -> Option<usize> {
        self.lookup(Callback::Resolve(p.iter().map(|s| s.to_string()).collect()))
    }
    fn value(&self, id: usize) -> Result<(SqlType, ScalarValue)> {
        self.driver.borrow_mut().callback(Callback::Value(id))
    }
    fn name(&self, id: usize) -> Result<(usize, String)> {
        self.driver.borrow_mut().callback(Callback::Name(id))
    }
    fn current_of(&self, n: &str) -> Result<Option<String>> {
        self.driver
            .borrow_mut()
            .callback(Callback::CurrentOf(n.into()))
    }
}

impl<'a> Driver<'a, '_> {
    fn bound<T>(&mut self, b: Binding, run: impl FnOnce(Bind<'_>) -> Result<T>) -> Result<T> {
        match b {
            Binding::Positional(values) => run(Bind::Positional(&values)),
            Binding::Named(mode) => run(Bind::Named(&mut ParametersProxy {
                driver: RefCell::new(self),
                mode,
            })),
        }
    }
    fn take(&mut self, id: u32) -> Result<Box<dyn Plan + 'a>> {
        self.plans.remove(&id).ok_or_else(sql_error::invalid_row)
    }
    pub fn dispatch(&mut self, r: Request) -> Result<Vec<u8>> {
        use Request::*;
        let host = || self.access.host();
        let catalog = || self.access.catalog.ok_or_else(sql_error::unsupported);
        let types = || self.access.types.ok_or_else(sql_error::unsupported);
        match r {
            Notice(d) => {
                if let Some(notice) = self.access.notice.as_mut() {
                    notice(*d)
                } else {
                    self.access.host()?.notice(*d)
                }
                done(())
            }
            Location(line, label) => done(host()?.location(line, &label)),
            Context => done(host()?.context()),
            Setting(n) => done(if let Some(setting) = self.access.setting {
                setting(&n)
            } else {
                host()?.setting(&n)
            }),
            Emit(rows) => {
                let sink = self
                    .access
                    .receiver
                    .as_mut()
                    .ok_or_else(sql_error::unsupported)?;
                rows.receive(|row| sink.emit(row).map(|_| true))?;
                done(())
            }
            AssignElement(a, o, i, v) => done(host()?.assign_element(&a, o, i, v)?),
            Assign(a, b, v) => done(host()?.assign(a, b, &v)?),
            CheckDomain(o, v) => done(host()?.check_domain(o, &v)?),
            Prepare(sql, b, p) => {
                let host = host()?;
                let plan = self.bound(b, |bind| host.prepare(&sql, bind, p))?;
                let id = self.token()?;
                let bytes = done((id, plan.columns(), plan.parameterized(), plan.constant()))?;
                self.plans.insert(id, plan);
                Ok(bytes)
            }
            PrepareExpression(sql, b) => {
                let host = host()?;
                let plan = self.bound(b, |bind| host.prepare(&sql, bind, Purpose::Expression))?;
                let id = self.token()?;
                let bytes = done((id, plan.columns(), plan.parameterized(), plan.constant(), plan.expression_parameters()))?;
                self.plans.insert(id, plan);
                Ok(bytes)
            }
            Evaluate(id, values) => {
                let plan = self.plans.get(&id).ok_or_else(sql_error::invalid_row)?;
                done(plan.try_evaluate(&values)?)
            }
            Execute(sql, b, d, n) => {
                let host = host()?;
                done(self.bound(b, |bind| host.execute(&sql, bind, d, n))?)
            }
            Read(id, d) => done(
                self.plans
                    .get(&id)
                    .ok_or_else(sql_error::invalid_row)?
                    .read(d)?,
            ),
            Forward(id) => {
                let sink = self
                    .access
                    .receiver
                    .as_mut()
                    .ok_or_else(sql_error::unsupported)?;
                let plan = self.plans.get(&id).ok_or_else(sql_error::invalid_row)?;
                done(sink.append_plan(plan.as_ref())?)
            }
            Stream(id, m) => {
                let plan = self.take(id)?;
                let mut batch = Batch::default();
                let mut send = |rows| self.callback::<bool>(Callback::Rows(rows));
                let result = plan
                    .stream(m, &mut |row| {
                        if !batch.push(&row, &mut send)? {
                            return Ok(false);
                        }
                        // A loop body can issue SQL before fetching the next row.
                        if matches!(m, StreamMode::Reentrant) {
                            batch.flush(&mut send)
                        } else {
                            Ok(true)
                        }
                    })
                    .and_then(|_| batch.flush(send).map(|_| ()));
                self.plans.insert(id, plan);
                done(result?)
            }
            Open(id, n, s, scroll, pinned) => done(self.take(id)?.open(&n, &s, scroll, pinned)?),
            Release(id) => {
                self.take(id)?;
                done(())
            }
            Available(n) => done(host()?.available(&n)?),
            Generate => done(host()?.generate()),
            Id(n) => done(host()?.id(&n)?),
            Close(n, a) => done(host()?.close(&n, a)?),
            Fetch(n, id, m, receive) => {
                let host = host()?;
                if receive {
                    done(host.fetch(
                        &n,
                        id,
                        m,
                        Some(&mut |cols, row, count| {
                            self.callback(Callback::Fetch(cols.into(), row, count))
                        }),
                    )?)
                } else {
                    done(host.fetch(&n, id, m, None)?)
                }
            }
            Input(s, o, m) => done(types()?.input(s, o, m)?),
            Output(v, o) => done(types()?.output(&v, o)?),
            DiagnosticValue(v, o) => done(types()?.diagnostic_value(&v, o)?),
            Record(row, ts) => done(types()?.record(row, &ts)?),
            DeclaredType(n) => done(catalog()?.declared_type(&n)?),
            TypeOid(s, n) => done(catalog()?.type_oid(s.as_deref(), &n)?),
            NamespaceOid(n) => done(catalog()?.namespace_oid(&n)?),
            IsComposite(o) => done(catalog()?.is_composite(o)?),
            ColumnType(s, t, c) => done(catalog()?.column_type(&s, &t, &c)?),
            CompositeFields(o) => done(catalog()?.composite_fields(o)?),
            CompositeSlots(o) => done(catalog()?.composite_slots(o)?),
            FunctionType(o) => done(catalog()?.function_type(o)?),
            ResolveType(o, m, c) => done(catalog()?.resolve_type(o, m, c)?),
            FormatType(o, m) => done(catalog()?.format_type(o, m)?),
            RangeSubtype(o) => done(catalog()?.range_subtype(o)?),
            ArrayType(o) => done(catalog()?.array_type(o)?),
            ArrayTypeOid(o) => done(catalog()?.array_type_oid(o)?),
            DomainType(o) => done(catalog()?.domain_type(o)?),
            AssignmentCast(a, b) => done(catalog()?.assignment_cast(a, b)?),
            _ => Err(failure("unexpected control request")),
        }
    }
}
