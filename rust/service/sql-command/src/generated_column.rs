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

use crate::expression_determinism::Context;

#[derive(Default)]
pub(crate) struct SourceShape {
    pub variables: bool,
    pub subquery: bool,
    pub aggregate: bool,
    pub window: bool,
    pub user_function: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum SourceError<E> {
    Engine(E),
    Variables,
    Subquery,
    Aggregate,
    Window,
    UserFunction,
    DisallowedGeneratedFunction,
    DisallowedIndexedFunction,
}

pub(crate) trait SourceBinder {
    type Error;

    fn apply_reference_name(&mut self, slot: usize);
    fn check_determinism(&mut self, context: Context) -> Result<(), Self::Error>;
    fn resolve_special_expressions(&mut self) -> Result<bool, Self::Error>;
}

pub(crate) fn bind_generated_source<B: SourceBinder>(
    binder: &mut B,
    shape: SourceShape,
    references: usize,
    context: Context,
    has_schema: bool,
) -> Result<(), SourceError<B::Error>> {
    use SourceError::*;

    for (present, error) in [
        (shape.variables, Variables),
        (shape.subquery, Subquery),
        (shape.aggregate, Aggregate),
        (shape.window, Window),
        (shape.user_function, UserFunction),
    ] {
        if present {
            return Err(error);
        }
    }
    for slot in 0..references {
        binder.apply_reference_name(slot);
    }
    if context != Context::Disabled {
        binder.check_determinism(context).map_err(Engine)?;
    }
    if has_schema && !binder.resolve_special_expressions().map_err(Engine)? {
        return Err(if context == Context::FunctionIndex {
            DisallowedIndexedFunction
        } else {
            DisallowedGeneratedFunction
        });
    }
    Ok(())
}

pub(crate) struct Reference {
    pub system_function: bool,
    pub qualified: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum Lookup {
    Table,
    Resolved,
}

pub(crate) struct Dependency {
    pub hidden: bool,
    pub generated: bool,
    pub auto_increment: bool,
    pub has_column_group: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReferenceError<E> {
    Engine(E),
    InvalidReference(usize),
    QualifiedColumn(usize),
    MissingColumn(usize),
    GeneratedDependency,
    AutoIncrementDependency,
}

pub(crate) trait DependencyBinder {
    type Error;

    fn reference(&self, slot: usize) -> Reference;
    fn lookup(&mut self, slot: usize, source: Lookup) -> Option<Dependency>;
    fn bind_column(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn add_column_group(&mut self) -> Result<(), Self::Error>;
    fn mark_source_column(&mut self);
}

pub(crate) fn bind_dependencies<B: DependencyBinder>(
    binder: &mut B,
    references: usize,
) -> Result<(), ReferenceError<B::Error>> {
    use ReferenceError::*;

    for slot in 0..references {
        let reference = binder.reference(slot);
        if reference.system_function {
            return Err(InvalidReference(slot));
        }
        if reference.qualified {
            return Err(QualifiedColumn(slot));
        }
        let dependency = binder.lookup(slot, Lookup::Table)
            .or_else(|| binder.lookup(slot, Lookup::Resolved))
            .filter(|column| !column.hidden)
            .ok_or(MissingColumn(slot))?;
        if dependency.generated {
            return Err(GeneratedDependency);
        }
        if dependency.auto_increment {
            return Err(AutoIncrementDependency);
        }

        binder.bind_column(slot).map_err(Engine)?;
        let group = if dependency.has_column_group {
            binder.add_column_group()
        } else {
            Ok(())
        };
        // A group write failure still leaves the bound source marked as a dependency.
        binder.mark_source_column();
        group.map_err(Engine)?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purity {
    Unchecked,
    GeneratedColumn,
    FunctionalIndex,
}

pub(crate) struct Finalization {
    pub generated: bool,
    pub collection: bool,
    pub infer_type: bool,
    pub purity: Purity,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FinalizationError<E> {
    Engine(E),
    DisallowedGeneratedFunction,
    DisallowedIndexedFunction,
}

pub(crate) trait ExpressionFinalizer {
    type Error;

    fn formalize_source(&mut self) -> Result<(), Self::Error>;
    fn resolve_collection_target(&mut self) -> Result<(), Self::Error>;
    fn erase_operand_casts(&mut self) -> Result<(), Self::Error>;
    fn prepare_validation_expression(&mut self, use_declared_cast: bool) -> Result<(), Self::Error>;
    fn formalize_validation_expression(&mut self) -> Result<(), Self::Error>;
    fn is_pure(&mut self) -> Result<bool, Self::Error>;
    fn extract_local_variables(&mut self) -> Result<(), Self::Error>;
    fn serialize_source(&mut self) -> Result<(), Self::Error>;
    fn validate_serialized_source(&mut self) -> Result<(), Self::Error>;
}

pub(crate) fn finish_expression<F: ExpressionFinalizer>(
    finalizer: &mut F,
    facts: Finalization,
) -> Result<(), FinalizationError<F::Error>> {
    use FinalizationError::{DisallowedGeneratedFunction, DisallowedIndexedFunction, Engine};

    finalizer.formalize_source().map_err(Engine)?;
    if facts.generated {
        if facts.collection {
            finalizer.resolve_collection_target().map_err(Engine)?;
        }
        finalizer.erase_operand_casts().map_err(Engine)?;
        finalizer.prepare_validation_expression(!facts.infer_type).map_err(Engine)?;
        finalizer.formalize_validation_expression().map_err(Engine)?;
        if facts.purity != Purity::Unchecked && !finalizer.is_pure().map_err(Engine)? {
            return Err(if facts.purity == Purity::FunctionalIndex {
                DisallowedIndexedFunction
            } else {
                DisallowedGeneratedFunction
            });
        }
        finalizer.extract_local_variables().map_err(Engine)?;
    }
    finalizer.serialize_source().map_err(Engine)?;
    finalizer.validate_serialized_source().map_err(Engine)
}

pub(crate) enum InferredType {
    KeepDeclared,
    Expression,
    EmptyVarchar,
}

pub(crate) fn generated_result_type(declared: bool, null_expression: bool) -> InferredType {
    if declared {
        InferredType::KeepDeclared
    } else if null_expression {
        InferredType::EmptyVarchar
    } else {
        InferredType::Expression
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ResolvedReference {
    pub user_function: bool,
    pub database_qualified: bool,
    pub table_qualifier_matches: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct ResolvedColumn {
    pub generated: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ResolvedReferenceError<E> {
    Service(E),
    UserFunction,
    DatabaseQualifier(usize),
    TableQualifier(usize),
    MissingColumn(usize),
    GeneratedColumn,
    DisallowedGeneratedFunction,
    DisallowedIndexedFunction,
}

pub(crate) trait ResolvedReferenceCatalog {
    type Error;

    fn reference(&self, slot: usize) -> ResolvedReference;
    fn lookup(&mut self, slot: usize, source: Lookup) -> Option<ResolvedColumn>;
    fn bind_column(&mut self, slot: usize) -> Result<(), Self::Error>;
}

pub(crate) fn bind_resolved_references<C: ResolvedReferenceCatalog>(
    catalog: &mut C,
    count: usize,
) -> Result<(), ResolvedReferenceError<C::Error>> {
    use ResolvedReferenceError::*;

    for slot in 0..count {
        let reference = catalog.reference(slot);
        if reference.user_function {
            return Err(UserFunction);
        }
        if reference.database_qualified {
            return Err(DatabaseQualifier(slot));
        }
        if !reference.table_qualifier_matches {
            return Err(TableQualifier(slot));
        }
        let column = catalog.lookup(slot, Lookup::Table)
            .or_else(|| catalog.lookup(slot, Lookup::Resolved))
            .ok_or(MissingColumn(slot))?;
        if column.generated {
            return Err(GeneratedColumn);
        }
        catalog.bind_column(slot).map_err(Service)?;
    }
    Ok(())
}

pub(crate) trait ResolvedExpressionCatalog: ResolvedReferenceCatalog {
    fn formalize(&mut self) -> Result<(), Self::Error>;
    fn erase_operand_casts(&mut self) -> Result<(), Self::Error>;
    fn decimal_precision(&self) -> Option<i32>;
    fn cap_decimal_precision(&mut self, precision: u8);
    fn validate_generated_functions(&mut self) -> Result<bool, Self::Error>;
}

pub(crate) fn bind_resolved_expression<C: ResolvedExpressionCatalog>(
    catalog: &mut C,
    count: usize,
    rewrite_index: bool,
    purity: Purity,
) -> Result<(), ResolvedReferenceError<C::Error>> {
    use ResolvedReferenceError::*;

    bind_resolved_references(catalog, count)?;
    catalog.formalize().map_err(Service)?;
    if rewrite_index {
        catalog.erase_operand_casts().map_err(Service)?;
        catalog.formalize().map_err(Service)?;
    }
    let max_precision = sql_decimal::MAX_PRECISION;
    if catalog.decimal_precision().is_some_and(|precision| precision > i32::from(max_precision)) {
        catalog.cap_decimal_precision(max_precision);
    }
    if purity != Purity::Unchecked && !catalog.validate_generated_functions().map_err(Service)? {
        return Err(if purity == Purity::FunctionalIndex {
            DisallowedIndexedFunction
        } else {
            DisallowedGeneratedFunction
        });
    }
    Ok(())
}

#[cfg(test)]
mod resolved_reference_tests {
    use super::*;

    enum SourceColumn { Absent, Plain, Generated }

    struct Catalog {
        qualifier_matches: bool,
        table: SourceColumn,
        resolved: SourceColumn,
        lookups: Vec<&'static str>,
        bound: bool,
        phases: Vec<&'static str>,
    }

    impl ResolvedExpressionCatalog for Catalog {
        fn formalize(&mut self) -> Result<(), ()> {
            self.phases.push("formalize");
            Ok(())
        }

        fn erase_operand_casts(&mut self) -> Result<(), ()> {
            self.phases.push("erase casts");
            Ok(())
        }

        fn decimal_precision(&self) -> Option<i32> {
            Some(i32::from(sql_decimal::MAX_PRECISION) + 1)
        }

        fn cap_decimal_precision(&mut self, precision: u8) {
            assert_eq!(precision, sql_decimal::MAX_PRECISION);
            self.phases.push("cap precision");
        }

        fn validate_generated_functions(&mut self) -> Result<bool, ()> {
            self.phases.push("validate functions");
            Ok(false)
        }
    }

    impl ResolvedReferenceCatalog for Catalog {
        type Error = ();

        fn reference(&self, _: usize) -> ResolvedReference {
            ResolvedReference {
                user_function: false,
                database_qualified: false,
                table_qualifier_matches: self.qualifier_matches,
            }
        }

        fn lookup(&mut self, _: usize, source: Lookup) -> Option<ResolvedColumn> {
            let column = match source {
                Lookup::Table => {
                    self.lookups.push("table");
                    &self.table
                }
                Lookup::Resolved => {
                    self.lookups.push("resolved");
                    &self.resolved
                }
            };
            match column {
                SourceColumn::Absent => None,
                SourceColumn::Plain => Some(ResolvedColumn { generated: false }),
                SourceColumn::Generated => Some(ResolvedColumn { generated: true }),
            }
        }

        fn bind_column(&mut self, _: usize) -> Result<(), ()> {
            self.bound = true;
            Ok(())
        }
    }

    #[test]
    fn generated_expression_resolves_against_the_original_schema_before_pending_columns() {
        use ResolvedReferenceError::*;
        use SourceColumn::*;

        let mut catalog = Catalog {
            qualifier_matches: false,
            table: Generated,
            resolved: Plain,
            lookups: Vec::new(),
            bound: false,
            phases: Vec::new(),
        };
        assert_eq!(bind_resolved_references(&mut catalog, 1), Err(TableQualifier(0)));
        assert!(catalog.lookups.is_empty());

        catalog.qualifier_matches = true;
        assert_eq!(bind_resolved_references(&mut catalog, 1), Err(GeneratedColumn));
        assert_eq!(catalog.lookups, ["table"]);
        assert!(!catalog.bound);

        catalog.lookups.clear();
        catalog.table = Absent;
        assert_eq!(bind_resolved_references(&mut catalog, 1), Ok(()));
        assert_eq!(catalog.lookups, ["table", "resolved"]);
        assert!(catalog.bound);
    }

    #[test]
    fn function_index_reformalizes_before_capping_and_validating_the_result() {
        let mut catalog = Catalog {
            qualifier_matches: true,
            table: SourceColumn::Plain,
            resolved: SourceColumn::Absent,
            lookups: Vec::new(),
            bound: false,
            phases: Vec::new(),
        };
        assert_eq!(
            bind_resolved_expression(&mut catalog, 1, true, Purity::FunctionalIndex),
            Err(ResolvedReferenceError::DisallowedIndexedFunction),
        );
        assert!(catalog.bound);
        assert_eq!(
            catalog.phases,
            ["formalize", "erase casts", "formalize", "cap precision", "validate functions"],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Finalizer {
        impure: bool,
        events: Vec<&'static str>,
    }

    impl ExpressionFinalizer for Finalizer {
        type Error = ();

        fn formalize_source(&mut self) -> Result<(), ()> {
            self.events.push("formalize source");
            Ok(())
        }

        fn resolve_collection_target(&mut self) -> Result<(), ()> {
            self.events.push("collection target");
            Ok(())
        }

        fn erase_operand_casts(&mut self) -> Result<(), ()> {
            self.events.push("erase casts");
            Ok(())
        }

        fn prepare_validation_expression(&mut self, use_declared_cast: bool) -> Result<(), ()> {
            self.events.push(if use_declared_cast { "cast" } else { "infer" });
            Ok(())
        }

        fn formalize_validation_expression(&mut self) -> Result<(), ()> {
            self.events.push("formalize validation");
            Ok(())
        }

        fn is_pure(&mut self) -> Result<bool, ()> {
            self.events.push("purity");
            Ok(!self.impure)
        }

        fn extract_local_variables(&mut self) -> Result<(), ()> {
            self.events.push("locals");
            Ok(())
        }

        fn serialize_source(&mut self) -> Result<(), ()> {
            self.events.push("serialize source");
            Ok(())
        }

        fn validate_serialized_source(&mut self) -> Result<(), ()> {
            self.events.push("validate serialized");
            Ok(())
        }
    }

    #[test]
    fn validates_the_cast_before_locals_and_serializes_the_source() {
        let mut finalizer = Finalizer::default();
        let facts = Finalization { generated: true, collection: true, infer_type: false, purity: Purity::GeneratedColumn };
        assert_eq!(finish_expression(&mut finalizer, facts), Ok(()));
        assert_eq!(finalizer.events, [
            "formalize source", "collection target", "erase casts", "cast", "formalize validation",
            "purity", "locals", "serialize source", "validate serialized",
        ]);
    }

    #[test]
    fn rejects_an_impure_index_before_storing_the_expression() {
        let mut finalizer = Finalizer { impure: true, ..Finalizer::default() };
        let facts = Finalization { generated: true, collection: false, infer_type: true, purity: Purity::FunctionalIndex };
        assert_eq!(finish_expression(&mut finalizer, facts), Err(FinalizationError::DisallowedIndexedFunction));
        assert_eq!(finalizer.events, ["formalize source", "erase casts", "infer", "formalize validation", "purity"]);
    }

    #[derive(Default)]
    struct Binder {
        table_hidden: bool,
        table_miss: bool,
        bad_group: bool,
        events: Vec<&'static str>,
    }

    impl DependencyBinder for Binder {
        type Error = &'static str;

        fn reference(&self, _: usize) -> Reference {
            Reference { system_function: false, qualified: false }
        }

        fn lookup(&mut self, _: usize, source: Lookup) -> Option<Dependency> {
            match source {
                Lookup::Table => {
                    self.events.push("table");
                    if self.table_miss {
                        return None;
                    }
                }
                Lookup::Resolved => self.events.push("resolved"),
            }
            Some(Dependency {
                hidden: self.table_hidden,
                generated: false,
                auto_increment: false,
                has_column_group: true,
            })
        }

        fn bind_column(&mut self, _: usize) -> Result<(), Self::Error> {
            self.events.push("bind");
            Ok(())
        }

        fn add_column_group(&mut self) -> Result<(), Self::Error> {
            self.events.push("group");
            if self.bad_group { Err("group") } else { Ok(()) }
        }

        fn mark_source_column(&mut self) {
            self.events.push("mark");
        }
    }

    #[test]
    fn dependencies_fall_back_only_on_miss_and_mark_a_bound_source_on_group_error() {
        let mut hidden = Binder { table_hidden: true, ..Binder::default() };
        assert_eq!(bind_dependencies(&mut hidden, 1), Err(ReferenceError::MissingColumn(0)));
        assert_eq!(hidden.events, ["table"]);

        let mut group_error = Binder { table_miss: true, bad_group: true, ..Binder::default() };
        assert_eq!(bind_dependencies(&mut group_error, 2), Err(ReferenceError::Engine("group")));
        assert_eq!(group_error.events, ["table", "resolved", "bind", "group", "mark"]);
    }
}

#[cfg(test)]
mod source_tests {
    use super::*;

    #[derive(Default)]
    struct Binder {
        steps: Vec<&'static str>,
        determinism_fails: bool,
    }

    impl SourceBinder for Binder {
        type Error = ();

        fn apply_reference_name(&mut self, _: usize) {
            self.steps.push("name");
        }

        fn check_determinism(&mut self, _: Context) -> Result<(), ()> {
            self.steps.push("determinism");
            if self.determinism_fails { Err(()) } else { Ok(()) }
        }

        fn resolve_special_expressions(&mut self) -> Result<bool, ()> {
            self.steps.push("default");
            Ok(false)
        }
    }

    #[test]
    fn generated_shape_reports_the_first_forbidden_construct_before_binding() {
        use SourceError::*;
        let mut binder = Binder::default();
        let cases = [
            (SourceShape { variables: true, subquery: true, ..Default::default() }, Variables),
            (SourceShape { subquery: true, aggregate: true, ..Default::default() }, Subquery),
            (SourceShape { aggregate: true, window: true, ..Default::default() }, Aggregate),
            (SourceShape { window: true, user_function: true, ..Default::default() }, Window),
            (SourceShape { user_function: true, ..Default::default() }, UserFunction),
        ];
        for (shape, expected) in cases {
            assert_eq!(
                bind_generated_source(&mut binder, shape, 1, Context::GeneratedColumn, true),
                Err(expected),
            );
        }
        assert!(binder.steps.is_empty());
    }

    #[test]
    fn generated_source_binds_names_then_checks_functions_before_default_rewrite() {
        let mut binder = Binder { determinism_fails: true, ..Default::default() };
        assert_eq!(
            bind_generated_source(&mut binder, SourceShape::default(), 2, Context::FunctionIndex, true),
            Err(SourceError::Engine(())),
        );
        assert_eq!(std::mem::take(&mut binder.steps), ["name", "name", "determinism"]);
        binder.determinism_fails = false;
        assert_eq!(
            bind_generated_source(&mut binder, SourceShape::default(), 1, Context::FunctionIndex, true),
            Err(SourceError::DisallowedIndexedFunction),
        );
        assert_eq!(std::mem::take(&mut binder.steps), ["name", "determinism", "default"]);
        assert_eq!(
            bind_generated_source(&mut binder, SourceShape::default(), 1, Context::Disabled, true),
            Err(SourceError::DisallowedGeneratedFunction),
        );
        assert_eq!(std::mem::take(&mut binder.steps), ["name", "default"]);
        assert_eq!(
            bind_generated_source(&mut binder, SourceShape::default(), 1, Context::GeneratedColumn, false),
            Ok(()),
        );
        assert_eq!(binder.steps, ["name", "determinism"]);
    }
}
