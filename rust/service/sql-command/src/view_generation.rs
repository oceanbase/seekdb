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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ReplacementTrigger {
    Missing,
    Recycled,
    Live,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DependentView {
    Missing,
    Invalid,
    Live,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ViewGenerationError<E> {
    Service(E),
    Conflict,
    RecycledTrigger,
}

pub(crate) trait ViewGenerationCatalog {
    type Error;

    fn allocate_identity(&mut self) -> Result<u64, Self::Error>;
    fn stage_view(&mut self, id: u64) -> Result<(), Self::Error>;
    fn expand_definition(&mut self) -> Result<(), Self::Error>;
    fn load_privileges(&mut self, original: u64) -> Result<usize, Self::Error>;
    fn stage_privilege(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn trigger_count(&self) -> usize;
    fn load_trigger(&mut self, slot: usize) -> Result<ReplacementTrigger, Self::Error>;
    fn stage_trigger(&mut self) -> Result<(), Self::Error>;
    fn dependent_count(&self) -> usize;
    fn dependent_view_id(&self, slot: usize) -> Option<u64>;
    fn load_dependent_view(&mut self, id: u64) -> Result<DependentView, Self::Error>;
    fn stage_dependent_view(&mut self) -> Result<(), Self::Error>;
}

pub(crate) fn generate_view<C: ViewGenerationCatalog>(
    catalog: &mut C,
    original: Option<u64>,
) -> Result<(), ViewGenerationError<C::Error>> {
    use ViewGenerationError::*;

    let id = catalog.allocate_identity().map_err(Service)?;
    catalog.stage_view(id).map_err(Service)?;
    catalog.expand_definition().map_err(Service)?;

    let Some(original) = original else {
        return Ok(());
    };
    for slot in 0..catalog.load_privileges(original).map_err(Service)? {
        catalog.stage_privilege(slot).map_err(Service)?;
    }
    for slot in 0..catalog.trigger_count() {
        match catalog.load_trigger(slot).map_err(Service)? {
            ReplacementTrigger::Missing => return Err(Conflict),
            ReplacementTrigger::Recycled => return Err(RecycledTrigger),
            ReplacementTrigger::Live => catalog.stage_trigger().map_err(Service)?,
        }
    }
    for slot in 0..catalog.dependent_count() {
        if let Some(id) = catalog.dependent_view_id(slot) {
            match catalog.load_dependent_view(id).map_err(Service)? {
                DependentView::Missing => return Err(Conflict),
                DependentView::Invalid => {}
                DependentView::Live => catalog.stage_dependent_view().map_err(Service)?,
            }
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Step {
        Allocate,
        Stage(u64),
        Expand,
        LoadPrivileges(u64),
        Privilege(usize),
        LookupTrigger,
        StageTrigger,
        LookupDependent(u64),
        StageDependent,
    }

    struct Catalog {
        calls: Vec<Step>,
        trigger: ReplacementTrigger,
    }

    impl ViewGenerationCatalog for Catalog {
        type Error = ();

        fn allocate_identity(&mut self) -> Result<u64, ()> {
            self.calls.push(Step::Allocate);
            Ok(81)
        }

        fn stage_view(&mut self, id: u64) -> Result<(), ()> {
            self.calls.push(Step::Stage(id));
            Ok(())
        }

        fn expand_definition(&mut self) -> Result<(), ()> {
            self.calls.push(Step::Expand);
            Ok(())
        }

        fn load_privileges(&mut self, original: u64) -> Result<usize, ()> {
            self.calls.push(Step::LoadPrivileges(original));
            Ok(2)
        }

        fn stage_privilege(&mut self, slot: usize) -> Result<(), ()> {
            self.calls.push(Step::Privilege(slot));
            Ok(())
        }

        fn trigger_count(&self) -> usize {
            1
        }

        fn load_trigger(&mut self, _: usize) -> Result<ReplacementTrigger, ()> {
            self.calls.push(Step::LookupTrigger);
            Ok(self.trigger)
        }

        fn stage_trigger(&mut self) -> Result<(), ()> {
            self.calls.push(Step::StageTrigger);
            Ok(())
        }

        fn dependent_count(&self) -> usize {
            3
        }

        fn dependent_view_id(&self, slot: usize) -> Option<u64> {
            [Some(7), None, Some(11)][slot]
        }

        fn load_dependent_view(&mut self, id: u64) -> Result<DependentView, ()> {
            self.calls.push(Step::LookupDependent(id));
            Ok(if id == 7 {
                DependentView::Invalid
            } else {
                DependentView::Live
            })
        }

        fn stage_dependent_view(&mut self) -> Result<(), ()> {
            self.calls.push(Step::StageDependent);
            Ok(())
        }
    }

    #[test]
    fn replacement_stages_only_live_dependents_after_original_privileges_and_triggers() {
        use Step::*;

        let mut catalog = Catalog {
            calls: Vec::new(),
            trigger: ReplacementTrigger::Live,
        };
        assert_eq!(generate_view(&mut catalog, None), Ok(()));
        assert_eq!(catalog.calls, [Allocate, Stage(81), Expand]);

        catalog.calls.clear();
        assert_eq!(generate_view(&mut catalog, Some(9)), Ok(()));
        assert_eq!(
            catalog.calls,
            [
                Allocate,
                Stage(81),
                Expand,
                LoadPrivileges(9),
                Privilege(0),
                Privilege(1),
                LookupTrigger,
                StageTrigger,
                LookupDependent(7),
                LookupDependent(11),
                StageDependent,
            ]
        );

        catalog.calls.clear();
        catalog.trigger = ReplacementTrigger::Recycled;
        assert_eq!(
            generate_view(&mut catalog, Some(9)),
            Err(ViewGenerationError::RecycledTrigger)
        );
        assert_eq!(
            catalog.calls,
            [
                Allocate,
                Stage(81),
                Expand,
                LoadPrivileges(9),
                Privilege(0),
                Privilege(1),
                LookupTrigger,
            ]
        );
    }
}
