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

#include "observer/mysql/obmp_base.h"
#include "rust/native_sql.h"

namespace oceanbase::observer
{

int native_connection_error(const sql::binding::NativeConnectionResult &result);
obmysql::ObServerStatusFlags native_connection_status(const sql::binding::NativeConnection &connection);

class MPNative : public ObMPBase
{
public:
  explicit MPNative(const share::ObGlobalContext &gctx) : ObMPBase(gctx) {}

protected:
  int deserialize() override { return common::OB_SUCCESS; }
  int process() override;

private:
  int reply_to_prepare(uint32_t statement_id, uint16_t count,
                       const rust::Vec<sql::binding::NativePointColumn> &columns,
                       const obmysql::ObServerStatusFlags &status);
  int execute_point(sql::binding::NativeConnection &connection,
                    const obmysql::ObMySQLRawPacket &packet);
  int reply_to_query(const sql::binding::NativeTextResult &result,
                     const obmysql::ObServerStatusFlags &status);
};

} // namespace oceanbase::observer
