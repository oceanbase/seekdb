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

#ifndef OCEANBASE_MYSQL_PROXY_OB_ISQL_CLIENT_H_
#define OCEANBASE_MYSQL_PROXY_OB_ISQL_CLIENT_H_

#include "lib/allocator/page_arena.h"
#include "lib/guard/ob_shared_guard.h"

namespace oceanbase
{
namespace common
{

namespace sqlclient
{
class ObISQLResultHandler;
class ObMySQLResult;
class ObISQLConnection;
using ObISQLConnectionGuard = common::ObSharedGuard<ObISQLConnection>;
class ObIExecutor;
};

inline bool is_zero_row(const int64_t row_count) { return 0 == row_count; }
inline bool is_single_row(const int64_t row_count) { return 1 == row_count; }
inline bool is_double_row(const int64_t row_count) { return 2 == row_count; }


class ObISQLClient
{
public:
  class ReadResult;

  ObISQLClient() {}
  virtual ~ObISQLClient() {}

  // sql string escape
  virtual int escape(const char *from, const int64_t from_size,
      char *to, const int64_t to_size, int64_t &out_size) = 0;

  // FIXME baihua: replace 'const char *' with 'const ObString &'
  // execute query and return data result
  virtual int read(ReadResult &res, const char *sql) { return this->read(res, sql, 0); }
  virtual int read(ReadResult &res, const char *sql, const int32_t group_id) = 0;

  // execute update sql
  virtual int write(const char *sql, int64_t &affected_rows) { return this->write(sql, 0, affected_rows); }
  virtual int write(const char *sql,  const int32_t group_id, int64_t &affected_rows) = 0;

  // executor execute
  int execute(sqlclient::ObIExecutor &executor)
  {
    UNUSEDx(executor);
    return OB_NOT_SUPPORTED;
  }

  virtual sqlclient::ObISQLConnection *get_connection() = 0;

  virtual int acquire_connection(sqlclient::ObISQLConnectionGuard &conn,
                                 const int32_t group_id);

  class ReadResult
  {
  public:
    const static int64_t BUF_SIZE = 24 * 1024;
    const static int64_t BUF_ALIGNMENT = 16;
    friend class ObISQLClient;

    ReadResult();
    virtual ~ReadResult();

    sqlclient::ObMySQLResult *mysql_result();
    // FIXME baihua: remove
    sqlclient::ObMySQLResult *get_result() { return mysql_result(); }
    int close();
    void reset();
    void reuse();
    void set_enable_use_result(bool val) { enable_use_result_ = val; }
    bool is_enable_use_result() { return enable_use_result_; }

    template <typename T, typename... Args>
    int create_handler(T *&res, Args &... args)
    {
      static_assert(sizeof(T) <= sizeof(buf_), "buffer not enough");
      static_assert(alignof(T) <= BUF_ALIGNMENT, "buffer alignment not enough");
      if (NULL != result_handler_) {
        reset();
      }
      res = new (buf_) T(args...);
      result_handler_ = res;
      return common::OB_SUCCESS;
    }
  private:
    sqlclient::ObISQLResultHandler *result_handler_;
    alignas(BUF_ALIGNMENT) char buf_[BUF_SIZE];
    bool enable_use_result_; // when true, use mysql_use_result() instead of mysql_store_result()
  };

protected:
  static int acquire_connection_from(ObISQLClient *client, sqlclient::ObISQLConnectionGuard &conn,
                                     const int32_t group_id)
  {
    return nullptr == client ? OB_NOT_INIT : client->acquire_connection(conn, group_id);
  }
};

} // end namespace common
} // end namespace oceanbase
#endif // OCEANBASE_MYSQL_PROXY_OB_ISQL_CLIENT_H_
