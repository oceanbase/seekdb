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

#ifndef OCEANBASE_MEMTABLE_OB_LOCK_WAIT_MGR_H_
#define OCEANBASE_MEMTABLE_OB_LOCK_WAIT_MGR_H_

#include <memory>
#include "rust/cxx.h"
#include "lib/allocator/ob_qsync.h"
#include "lib/hash/ob_fixed_hash2.h"
#include "common/ob_tablet_id.h"
#include "lib/oblog/ob_log_module.h"
#include "lib/utility/utility.h"
#include "rpc/ob_lock_wait_node.h"
#include "rpc/ob_request.h"
#include "share/ob_thread_pool.h"
#include "query/session/ob_deadlock_session.h"
#include "data_plane/memtable/ob_lock_wait_service.h"

namespace oceanbase
{
namespace transaction::transaction_rs
{
struct LockReleaseHandle;
}

namespace memtable
{
class ObLockWaitMgr: public share::ObThreadPool
{
public:
  enum { LOCK_BUCKET_COUNT = 16384};
  typedef rpc::ObLockWaitNode Node;
  typedef FixedHash2<Node> Hash;

public:
  ObLockWaitMgr();
  ~ObLockWaitMgr();

  static int server_module_init(
      ObLockWaitMgr *&lock_wait_mgr,
      query::ObIDeadlockSessionService &session_service,
      data_plane::ObILockWaitService &repost_service);
  static int server_module_init(ObLockWaitMgr *&lock_wait_mgr);
  int init(
      query::ObIDeadlockSessionService &session_service,
      data_plane::ObILockWaitService &repost_service);
  bool is_inited() { return is_inited_; };
  int start();
  void stop();
  void destroy();
  // periodicly check requests which may be killed or tmeout
  void run1();
  void wait() { share::ObThreadPool::wait(); }
  // Preprocessing before handling the request, which primarily sets up the
  // local variables, thread_node and hold_key.
  void setup(Node &node, int64_t recv_ts)
  {
    reset_pending_native_wait();
    node.reset_need_wait();
    node.recv_ts_ = recv_ts;
    get_thread_node() = &node;
    get_thread_hold_key() = node.hold_key_;
    node.hold_key_ = 0;
  }
  // clear the local variable, thread_node. NB: we should wakeup the reqyest
  // based on the thread_key, because the key for the request may be changed
  static void clear_thread_node() {
    reset_pending_native_wait();
    get_thread_node() = nullptr;
  }
  static void reset_pending_native_wait();
  // When the request ends, the thread worker will check whether the retry is
  // needed. And if so, it will push the request into the lock_wait_mgr based on
  // whether request encounters a conflict and needs to retry
  bool post_process(bool need_retry, bool& need_wait);
  // setup the retry parameter on the request
  void post_native_wait(::rust::Box<transaction::transaction_rs::LockReleaseHandle> watch,
                        const ObTabletID &tablet_id, int64_t deadline_us,
                        uint32_t session_id, int64_t transaction_id);
  void wakeup_native(int64_t transaction_id);
  bool next(Node &cursor, bool first);

  static Node*& get_thread_node()
  {
    RLOCAL_INLINE(Node*, node);
    return node;
  }

protected:
  // check whether there exits requests already timeoutt or need be
  // retried(session is killed, deadlocked or son on), and wakeup and retry them
  ObLink* check_timeout();
  // reclaim the chained reuqests
  void retire_node(ObLink*& tail, Node* node);
  // wakeup the request and put into the thread worker queue
  virtual int repost(Node* node);

private:
  bool wait(Node* node);
  bool wait_native(Node *node);
  void wakeup_ready(uint64_t hash);
private:

  static uint64_t& get_thread_hold_key()
  {
    RLOCAL_INLINE(uint64_t, hold_key);
    return hold_key;
  }

  ObQSync& get_qs()
  {
    static ObQSync qsync;
    return qsync;
  }

  bool is_hash_empty()
  {
    return 0 == ATOMIC_LOAD(&total_wait_node_);
  }

private:
  int init_(query::ObIDeadlockSessionService *session_service,
            data_plane::ObILockWaitService *repost_service);
  bool is_inited_;
  query::ObIDeadlockSessionService *session_service_;
  data_plane::ObILockWaitService *repost_service_;
  Hash hash_;
  char hash_buf_[sizeof(SpHashNode) * LOCK_BUCKET_COUNT];
  int64_t last_check_session_idle_ts_;
  class NativeWaits;
  std::unique_ptr<NativeWaits> native_waits_;

  int64_t total_wait_node_;
};

inline void advance_tlocal_request_lock_wait_stat(rpc::RequestLockWaitStat::RequestStat new_stat) {
  rpc::ObLockWaitNode *node = memtable::ObLockWaitMgr::get_thread_node();
  if (OB_NOT_NULL(node)) {
    node->advance_stat(new_stat);
  }
}

}; // end namespace memtable
}; // end namespace oceanbase

#endif /* OCEANBASE_MEMTABLE_OB_LOCK_WAIT_MGR_H_ */
