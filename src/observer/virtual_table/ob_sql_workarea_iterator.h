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

#pragma once

#include "share/rc/ob_server_runtime.h"
#include "sql/engine/ob_sql_memory_manager.h"

namespace oceanbase
{
namespace observer
{

class SqlWorkareaIterator
{
public:
  int init()
  {
    return nullptr == share::server_service<sql::ObSqlMemoryManager>()
        ? common::OB_ERR_UNEXPECTED : common::OB_SUCCESS;
  }

protected:
  template <typename Read, typename Output>
  int read_workarea_once(Read read, Output &output)
  {
    int ret = common::OB_SUCCESS;
    if (done_) {
      ret = common::OB_ITER_END;
    } else {
      SERVER_MODULE_SCOPE {
        sql::ObSqlMemoryManager *manager = share::server_service<sql::ObSqlMemoryManager>();
        if (nullptr != manager) {
          ret = (manager->*read)(output);
        }
      }
      done_ = true;
    }
    return ret;
  }

  bool done_ = false;
};

template <typename Row>
class SqlWorkareaBatchIterator : public SqlWorkareaIterator
{
public:
  ~SqlWorkareaBatchIterator() { destroy(); }

  void destroy() { reset(); }

  void reset()
  {
    rows_.reset();
    cursor_ = 0;
    done_ = false;
  }

protected:
  template <typename Read>
  int fetch_workarea_batch(Read read)
  {
    cursor_ = 0;
    rows_.reset();
    return read_workarea_once(read, rows_);
  }

  template <typename FetchBatch>
  int next_workarea_row(Row *&row, FetchBatch fetch_batch)
  {
    int ret = common::OB_SUCCESS;
    if (cursor_ < 0 || cursor_ > rows_.count()) {
      ret = common::OB_ERR_UNEXPECTED;
    } else {
      while (OB_SUCC(ret) && cursor_ >= rows_.count()) {
        ret = fetch_batch();
      }
    }
    if (OB_SUCC(ret)) {
      row = &rows_.at(cursor_);
      ++cursor_;
    }
    return ret;
  }

  common::ObSEArray<Row, 32> rows_;
  int64_t cursor_ = 0;
};

} // namespace observer
} // namespace oceanbase
