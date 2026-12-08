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

#pragma once

#include "sql/resolver/dml/ob_dml_resolver.h"

namespace oceanbase::sql {

namespace command { struct TableLockCompiler; }

class LockTableResolver : public ObDMLResolver {
public:
  explicit LockTableResolver(ObResolverParams &params) : ObDMLResolver(params) {}
  int resolve(const peg::Node &node);

private:
  friend struct command::TableLockCompiler;
};

}
