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

mod graph;
use graph::Graph;
use std::cell::RefCell;
wit_bindgen::generate!({path:"search.wit",world:"plugin"});
thread_local! { static INDEX: RefCell<Option<Graph>> = const {RefCell::new(None)}; }
struct Hnsw;
impl Guest for Hnsw {
    fn load(index: Vec<u8>) {
        INDEX.with(|slot| slot.replace(Some(Graph::load(&index))));
    }
    fn search(query: Vec<f32>) -> Vec<u32> {
        INDEX.with(|slot| slot.borrow_mut().as_mut().unwrap().search(&query))
    }
}
export!(Hnsw);
