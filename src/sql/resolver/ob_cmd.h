/*
 * Copyright (c) 2025 OceanBase.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

#ifndef OCEANBASE_SQL_RESOLVER_OB_CMD_
#define OCEANBASE_SQL_RESOLVER_OB_CMD_

#include <stdint.h>

namespace oceanbase
{
namespace sql
{

namespace command
{
enum class DispatchRoute : uint8_t;
}

class ObICmd
{
public:
  virtual int get_cmd_type() const = 0;
  virtual command::DispatchRoute dispatch_route() const { return {}; }
  virtual bool cause_implicit_commit() const { return false; }
};

}
}
#endif /* OCEANBASE_SQL_RESOLVER_OB_CMD_ */
//// end of header file

