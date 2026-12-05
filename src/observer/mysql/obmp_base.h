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

#ifndef OCEANBASE_OBSERVER_MYSQL_OBMP_BASE_H_
#define OCEANBASE_OBSERVER_MYSQL_OBMP_BASE_H_

#include "rpc/frame/ob_sql_processor.h"
#include "share/ob_server_struct.h"
#include "query/protocol/ob_mysql_packet_sender.h"

namespace oceanbase
{
namespace observer
{

class ObMPBase : public rpc::frame::ObSqlProcessor {
public:
  explicit ObMPBase(const share::ObGlobalContext &gctx);
  virtual ~ObMPBase();

  int64_t get_process_timestamp() const { return process_timestamp_; };
protected:
  void cleanup() final {}
  virtual int setup_packet_sender();
  virtual int before_process();
  virtual int response(const int retcode) final;
  virtual int after_process(int error_code);
  void disconnect();
  void force_disconnect();

  bool is_conn_valid() const { return packet_sender_.is_conn_valid(); }

  // Response a packet to client peer.
  //
  // It'll wake up responding IO thread and then wait for that thread
  // write the data back to this fd. After data has been sent out, IO
  // thread will wake up this thread in turn.
  //
  OB_INLINE int response_packet(obmysql::ObMySQLPacket &pkt) {
    return packet_sender_.response_packet(pkt);
  }

  /// send a error packet to client
  int send_error_packet(int err,
                        const char* errmsg,
                        void *extra_err_info = NULL);

  ObSMConnection *get_conn() const;
  int flush_buffer(bool is_last);

  const share::ObGlobalContext &gctx_;
  ObMPPacketSender packet_sender_;
private:
  DISALLOW_COPY_AND_ASSIGN(ObMPBase);
  int64_t process_timestamp_;
}; // end of class ObMPBase

} // end of namespace observer
} // end of namespace oceanbsae

#endif // OCEANBASE_OBSERVER_MYSQL_OBMP_BASE_H_
