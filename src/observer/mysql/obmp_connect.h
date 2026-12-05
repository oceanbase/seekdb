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

#ifndef _OBMP_CONNECT_H_
#define _OBMP_CONNECT_H_

#include "rpc/obmysql/ob_login_info.h"
#include "observer/mysql/obmp_base.h"

namespace oceanbase
{
namespace observer
{
struct ObSMConnection;

ObString extract_user_name(const ObString &in);

class ObMPConnect
    : public ObMPBase
{
public:
  explicit ObMPConnect(const share::ObGlobalContext &gctx);
  virtual ~ObMPConnect();

protected:
  int process();
  int deserialize();

private:
  int check_client_property(ObSMConnection &conn);
  int verify_connection() const;
  int verify_ip_white_list() const;
  int process_native_login(ObSMConnection &conn);
  int set_client_version(ObSMConnection &conn);
private:
  DISALLOW_COPY_AND_ASSIGN(ObMPConnect);
  obmysql::ObHandshakeResponse hsr_;
  common::ObString user_name_;
  common::ObString client_ip_;
  common::ObString db_name_;
  char client_ip_buf_[common::MAX_IP_ADDR_LENGTH + 1];
  int deser_ret_;
  ObArenaAllocator allocator_;
}; // end of class ObMPConnect

} // end of namespace observer
} // end of namespace oceanbase

#endif /* _OBMP_CONNECT_H_ */
