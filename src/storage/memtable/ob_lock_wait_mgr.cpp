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

#include "data_plane/transaction/ob_lock_wait_stat.h"
#include "ob_lock_wait_mgr.h"
#include "lib/thread/ob_thread_name.h"
#include "rust/transaction.h"
#include <mutex>
#include <optional>
#include <unordered_map>
#include "share/rc/ob_server_runtime.h"

using namespace oceanbase;
// replace function in library
void request_finish_callback()
{
  bool unused = false;
  memtable::ObLockWaitMgr *lock_wait_mgr = ::oceanbase::share::server_service<::oceanbase::memtable::ObLockWaitMgr>();
  if (OB_ISNULL(lock_wait_mgr)) {
  } else {
    lock_wait_mgr->post_process(false, unused);
  }
  memtable::ObLockWaitMgr::clear_thread_node();
}

namespace oceanbase
{

using namespace storage;
using namespace common::hash;
using namespace common;
using namespace share;

namespace memtable
{

static uint64_t hash_native_tx(const int64_t id)
{
  constexpr uint64_t transaction_prefix = 3ULL << 62;
  return murmurhash(&id, sizeof(id), 0) | transaction_prefix | 1;
}

using NativeWait = ::rust::Box<transaction::transaction_rs::LockReleaseHandle>;

static std::optional<NativeWait> &pending_native_wait()
{
  thread_local std::optional<NativeWait> pending;
  return pending;
}

class ObLockWaitMgr::NativeWaits
{
public:
  void park(Node *node, NativeWait watch)
  {
    std::lock_guard guard(mutex_);
    parked_.insert_or_assign(node, std::move(watch));
  }

  void forget(Node *node)
  {
    std::lock_guard guard(mutex_);
    parked_.erase(node);
  }

  bool ready(Node *node)
  {
    std::lock_guard guard(mutex_);
    const auto it = parked_.find(node);
    return it == parked_.end() || it->second->is_ready();
  }

private:
  std::mutex mutex_;
  std::unordered_map<Node *, NativeWait> parked_;
};

ObLockWaitMgr::ObLockWaitMgr()
    : is_inited_(false),
      session_service_(nullptr),
      repost_service_(nullptr),
      hash_(hash_buf_, sizeof(hash_buf_)),
      native_waits_(std::make_unique<NativeWaits>()),
      total_wait_node_(0)
{
}

ObLockWaitMgr::~ObLockWaitMgr() {}

int ObLockWaitMgr::server_module_init(
    ObLockWaitMgr *&lock_wait_mgr,
    query::ObIDeadlockSessionService &session_service,
    data_plane::ObILockWaitService &repost_service)
{
  return lock_wait_mgr->init(session_service, repost_service);
}

int ObLockWaitMgr::server_module_init(ObLockWaitMgr *&lock_wait_mgr)
{
  return lock_wait_mgr->init_(nullptr, nullptr);
}

int ObLockWaitMgr::init(
    query::ObIDeadlockSessionService &session_service,
    data_plane::ObILockWaitService &repost_service)
{
  return init_(&session_service, &repost_service);
}

int ObLockWaitMgr::init_(query::ObIDeadlockSessionService *session_service,
                        data_plane::ObILockWaitService *repost_service)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(is_inited_)) {
    ret = OB_INIT_TWICE;
    TRANS_LOG(WARN, "ob lock wait mgr already init", K(ret), K(is_inited_));
  } else {
    session_service_ = session_service;
    repost_service_ = repost_service;
    share::ObThreadPool::set_run_wrapper(share::server_runtime());
    last_check_session_idle_ts_ = ObClockGenerator::getClock();
    total_wait_node_ = 0;
    is_inited_ = true;
  }
  TRANS_LOG(INFO, "LockWaitMgr.init", K(ret));
  return ret;
}

int ObLockWaitMgr::start() {
  int ret = share::ObThreadPool::start();
  TRANS_LOG(INFO, "LockWaitMgr.start", K(ret));
  return ret;
}

void ObLockWaitMgr::stop() {
  share::ObThreadPool::stop();
  TRANS_LOG(INFO, "LockWaitMgr.stop");
}
void ObLockWaitMgr::destroy() {
  is_inited_ = false;
  total_wait_node_ = 0;
}

void ObLockWaitMgr::run1()
{
  lib::set_thread_name("LockWaitMgr");
  while(!has_set_stop() || !is_hash_empty()) {
    if (ATOMIC_LOAD(&total_wait_node_) > 0) {
      ObLink* iter = check_timeout();
      while (NULL != iter) {
        Node* cur = CONTAINER_OF(iter, Node, retire_link_);
        iter = iter->next_;
        (void)repost(cur);
      }
    }
    ob_usleep(100000, true/*is_idle_sleep*/);
  }
}


bool ObLockWaitMgr::post_process(bool need_retry, bool& need_wait)
{
  bool queued = false;
  Node *node = get_thread_node();
  if (node != nullptr) {
    need_wait = false;
    const uint64_t hold_key = get_thread_hold_key();
    if (hold_key != 0) {
      wakeup_ready(hold_key);
    }
    if (need_retry && repost_service_ != nullptr && (need_wait = node->need_wait())) {
      advance_tlocal_request_lock_wait_stat(rpc::RequestLockWaitStat::RequestStat::INQUEUE);
      queued = wait_native(node);
      if (!queued) {
        advance_tlocal_request_lock_wait_stat(rpc::RequestLockWaitStat::RequestStat::OUTQUEUE);
      }
    }
  }
  reset_pending_native_wait();
  return queued;
}

bool ObLockWaitMgr::wait_native(Node *node)
{
  auto &pending = pending_native_wait();
  if (!pending) {
    return false;
  }
  native_waits_->park(node, std::move(*pending));
  pending.reset();
  const bool queued = wait(node);
  if (!queued) {
    native_waits_->forget(node);
  }
  return queued;
}

bool ObLockWaitMgr::wait(Node* node)
{
  int err = 0;
  bool wait_succ = false;
  uint64_t hash = node->hash();
  ATOMIC_INC(&total_wait_node_);
  if (has_set_stop()) {
    // wait fail if _stop
  } else if (!native_waits_->ready(node)) {
    Node* tmp_node = NULL;
    {
      CriticalGuard(get_qs());
      node->try_lock_times_++;
      while(-EAGAIN == (err = hash_.insert(node)))
        ;
      assert(0 == err);

      // Recheck the Rust ticket after publishing the request.
      if (has_set_stop() || native_waits_->ready(node)) {
        while(-EAGAIN == (err = hash_.del(node, tmp_node)))
          ;
        if (0 != err) {
          wait_succ = true; // maybe repost by checktimeout
          node = NULL;
        } else {
          node->try_lock_times_--;
        }
      } else {
        wait_succ = true;
      }
    }
    // 4. it should be promised that no other threads is visting the request if
    // the wait sync is needed
    if (NULL != tmp_node) {
      WaitQuiescent(get_qs());
    }
  }
  if (!wait_succ) {
    ATOMIC_DEC(&total_wait_node_);
  }
  TRANS_LOG(TRACE, "LockWaitMgr.wait", K(wait_succ), K(has_set_stop()), KP(node), K(hash));
  return wait_succ;
}

bool ObLockWaitMgr::next(Node &cursor, bool first)
{
  CriticalGuard(get_qs());
  Node *node = hash_.next(first ? nullptr : &cursor);
  if (node == nullptr) {
    return false;
  }
  cursor = *node;
  node = hash_.get_next_internal(cursor.hash());
  while (node != nullptr && node->hash() < cursor.hash()) {
    node = static_cast<Node *>(link_next(node));
  }
  if (node != nullptr && node->hash() == cursor.hash()) {
    cursor.set_block_sessid(node->sessid_);
  }
  return true;
}

ObLink* ObLockWaitMgr::check_timeout()
{
  ObLink* tail = NULL;
  Node* iter = NULL;
  Node* node2del = NULL;
  bool need_check_session = false;
  const int64_t MAX_WAIT_TIME_US = 10 * 1000 * 1000;
  // FIX: 
  // lower down session idle check frequency to 10s
  int64_t curr_ts = ObClockGenerator::getClock();
  if (curr_ts - last_check_session_idle_ts_ > MAX_WAIT_TIME_US) {
    need_check_session = true;
    last_check_session_idle_ts_ = curr_ts;
  }
  {
    CriticalGuard(get_qs());
    while(NULL != (iter = hash_.quick_next(iter))) {
      if (NULL != node2del) {
        retire_node(tail, node2del);
        node2del = NULL;
      }
      uint64_t hash = iter->hash();
      if (native_waits_->ready(iter)) {
        iter->on_retry_lock(hash);
        node2del = iter;
      } else if (iter->is_timeout() || has_set_stop()) {
        TRANS_LOG_RET(WARN, OB_TIMEOUT, "LOCK_MGR: req wait lock timeout", K(*iter));
        need_check_session = true;
        node2del = iter;
      }
      if (need_check_session && iter->sessid_ != 0 && session_service_ != nullptr) {
        int ret = OB_SUCCESS;
        query::ObDeadlockSessionGuard guard(*session_service_);
        query::ObLockWaitSessionFacts session_facts;
        if (OB_FAIL(guard.acquire(iter->sessid_))) {
        } else if (OB_FAIL(guard.get_lock_wait_facts(session_facts))) {
        } else if (OB_UNLIKELY(session_facts.is_terminated_)) {
          // session is killed, just pop the request
          node2del = iter;
          TRANS_LOG(INFO, "session is killed, pop the request",  "sessid", iter->sessid_, K(*iter),
                    "terminate_error", session_facts.terminate_error_);
        } else if (NULL == node2del && curr_ts - iter->lock_ts_ > MAX_WAIT_TIME_US/2) {
          // in order to prevent missing to wakeup request, so we force to wakeup every 5s
          node2del = iter;
          iter->on_retry_lock(hash);
          TRANS_LOG_RET(WARN, OB_ERR_TOO_MUCH_TIME, "LOCK_MGR: req wait lock cost too much time", K(*iter));
        }
        if (guard.is_valid()) {
          TRANS_LOG(INFO, "check transaction state",
                    "has_transaction", session_facts.has_transaction_,
                    "transaction_id", session_facts.transaction_id_);
        }
      }
    }
    if (NULL != node2del) {
      retire_node(tail, node2del);
    }
  }
  if (NULL != tail) {
    WaitQuiescent(get_qs());
  }
  return tail;
}

void ObLockWaitMgr::retire_node(ObLink*& tail, Node* node)
{
  int err = 0;
  Node* tmp_node = NULL;
  while (-EAGAIN == (err = hash_.del(node, tmp_node)))
    ;
  if (0 == err) {
    node->retire_link_.next_ = tail;
    tail = &node->retire_link_;
    ATOMIC_DEC(&total_wait_node_);
  }
}

void ObLockWaitMgr::reset_pending_native_wait()
{
  pending_native_wait().reset();
}

void ObLockWaitMgr::post_native_wait(
    NativeWait watch,
    const ObTabletID &tablet_id, const int64_t deadline_us,
    const uint32_t session_id, const int64_t transaction_id)
{
  Node *node = get_thread_node();
  if (node != nullptr) {
    const uint64_t holder = watch->holder();
    const uint64_t hash = hash_native_tx(holder);
    if (get_thread_hold_key() == hash) {
      get_thread_hold_key() = 0;
    }
    pending_native_wait().emplace(std::move(watch));
    node->set(node, hash, 0, deadline_us, tablet_id.id(), 0, 0, "",
              session_id, common::INVALID_SESSID, transaction_id, holder);
    node->set_need_wait();
    advance_tlocal_request_lock_wait_stat(rpc::RequestLockWaitStat::RequestStat::CONFLICTED);
  }
}

void ObLockWaitMgr::wakeup_native(const int64_t transaction_id)
{
  wakeup_ready(hash_native_tx(transaction_id));
}

void ObLockWaitMgr::wakeup_ready(const uint64_t hash)
{
  while (!is_hash_empty()) {
    Node *ready = nullptr;
    {
      CriticalGuard(get_qs());
      for (Node *node = hash_.get_next_internal(hash);
           node != nullptr && node->hash() <= hash;
           node = static_cast<Node *>(link_next(node))) {
        if (node->hash() == hash && native_waits_->ready(node)) {
          int error;
          while ((error = hash_.del(node, ready)) == -EAGAIN) {
          }
          if (error == 0) {
            ATOMIC_DEC(&total_wait_node_);
            break;
          }
          ready = nullptr;
        }
      }
    }
    if (ready == nullptr) {
      break;
    }
    WaitQuiescent(get_qs());
    ready->on_retry_lock(hash);
    (void)repost(ready);
  }
}

int ObLockWaitMgr::repost(Node* node)
{
  int ret = OB_SUCCESS;
  native_waits_->forget(node);
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
    TRANS_LOG(ERROR, "lock wait mgr not inited", K(ret));
  } else {
    node->advance_stat(rpc::RequestLockWaitStat::RequestStat::OUTQUEUE);
    if (OB_ISNULL(repost_service_)) {
      ret = OB_NOT_INIT;
      TRANS_LOG(WARN, "lock wait service is not initialized", K(ret));
    } else if (OB_FAIL(repost_service_->repost_lock_wait_request((void*)node))) {
    }
  }

  return ret;
}

}; // end namespace memtable

namespace data_plane
{

void begin_lock_wait_request()
{
  memtable::advance_tlocal_request_lock_wait_stat(
      rpc::RequestLockWaitStat::RequestStat::START);
}

void end_lock_wait_request()
{
  memtable::advance_tlocal_request_lock_wait_stat(
      rpc::RequestLockWaitStat::RequestStat::END);
}

} // namespace data_plane
}; // end namespace oceanbase
