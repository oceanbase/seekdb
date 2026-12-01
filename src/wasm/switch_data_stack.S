# Copyright (c) 2026 OceanBase.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

.text
.globaltype __stack_pointer, i32
.tabletype __indirect_function_table, funcref
.functype emscripten_stack_get_base () -> (i32)
.functype emscripten_stack_get_end () -> (i32)
.functype emscripten_stack_set_limits (i32, i32) -> ()
.functype wasm_sync_stack_checks (i32) -> ()
.functype wasm_verify_stack_cookie () -> ()

.globl wasm_switch_data_stack
wasm_switch_data_stack:
  .functype wasm_switch_data_stack (i32, i32, i32, i32) -> (i32)
  # Keep all saved state in Wasm locals, outside both C data stacks.
  .local i32, i32, i32, i32
  call wasm_verify_stack_cookie
  call emscripten_stack_get_base
  local.set 4
  call emscripten_stack_get_end
  local.set 5
  global.get __stack_pointer
  local.set 6

  local.get 3
  local.get 2
  call emscripten_stack_set_limits
  i32.const 1
  call wasm_sync_stack_checks
  local.get 3
  i32.const 16
  i32.sub
  global.set __stack_pointer

  local.get 1
  local.get 0
  call_indirect (i32) -> (i32)
  local.set 7

  call wasm_verify_stack_cookie
  local.get 4
  local.get 5
  call emscripten_stack_set_limits
  i32.const 0
  call wasm_sync_stack_checks
  local.get 6
  global.set __stack_pointer
  call wasm_verify_stack_cookie
  local.get 7
  end_function
