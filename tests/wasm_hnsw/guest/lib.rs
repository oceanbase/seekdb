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

#[cfg(not(feature = "shared"))]
mod graph;
#[cfg(not(feature = "shared"))]
mod resident {
    use super::graph::{Graph, Workspace};
    use std::cell::RefCell;
    wit_bindgen::generate!({path:"search.wit",world:"plugin"});
    thread_local! { static INDEX: RefCell<Option<(Graph,Workspace)>> = const {RefCell::new(None)}; }
    struct Hnsw;
    impl Guest for Hnsw {
        fn load(index: Vec<u8>) {
            let graph = Graph::load(&index);
            let state = graph.workspace();
            INDEX.with(|slot| slot.replace(Some((graph, state))));
        }
        fn search(query: Vec<f32>) -> Vec<u32> {
            INDEX.with(|slot| {
                let mut index = slot.borrow_mut();
                let (graph, state) = index.as_mut().unwrap();
                graph.search(state, &query)
            })
        }
    }
    export!(Hnsw);
}
#[cfg(feature = "shared")]
mod traversal;
#[cfg(feature = "shared")]
mod shared {
    wit_bindgen::generate!({path:"search.wit",world:"shared"});
    struct Shared;
    impl Guest for Shared {
        fn traverse(entry: u32, initial_distance: u32, levels: u32) -> Vec<u32> {
            super::traversal::search(entry, initial_distance, levels, expand)
        }
    }
    export!(Shared);
}
