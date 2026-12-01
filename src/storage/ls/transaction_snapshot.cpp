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

#define USING_LOG_PREFIX STORAGE

#include "data_plane/transaction/ob_tx_read_snapshot.h"
#include "data_plane/transaction/ob_tx_options.h"
#include "common/storage/ob_sequence.h"

#include <utility>

namespace oceanbase
{
using namespace common;
using namespace share;

namespace transaction
{

ObTxIsolationLevel tx_isolation_from_str(const ObString &s)
{
  static const ObString LEVEL_NAME[4] =
    {
     "READ-UNCOMMITTED",
     "READ-COMMITTED",
     "REPEATABLE-READ",
     "SERIALIZABLE"
    };
  ObTxIsolationLevel r = ObTxIsolationLevel::INVALID;
  for (int32_t i = 0; i < 4; i++) {
    if (0 == LEVEL_NAME[i].case_compare(s)) {
      r = static_cast<ObTxIsolationLevel>(i);
      break;
    }
  }
  return r;
}

OB_SERIALIZE_MEMBER(ObTxParam,
                    timeout_us_,
                    lock_timeout_us_,
                    access_mode_,
                    isolation_);

ObTxParam::ObTxParam()
  : timeout_us_(0),
    lock_timeout_us_(-1),
    access_mode_(ObTxAccessMode::RW),
    isolation_(ObTxIsolationLevel::RC)
{}
bool ObTxParam::is_valid() const
{
  return timeout_us_ > 0
    && lock_timeout_us_ >= -1
    && access_mode_ != ObTxAccessMode::INVL
    && isolation_ != ObTxIsolationLevel::INVALID;
}
ObTxParam::~ObTxParam()
{
  timeout_us_ = 0;
  lock_timeout_us_ = -1;
  access_mode_ = ObTxAccessMode::INVL;
  isolation_ = ObTxIsolationLevel::INVALID;
}

OB_SERIALIZE_MEMBER(ObTxSnapshot, tx_id_, version_, scn_, elr_);
OB_DEF_SERIALIZE(ObTxReadSnapshot)
{
  int ret = OB_SUCCESS;
  if (local_read_view_) {
    ret = OB_NOT_SUPPORTED;
  } else {
    LST_DO_CODE(OB_UNIS_ENCODE, valid_, core_, source_, uncertain_bound_, has_write_state_, committed_);
  }
  return ret;
}

OB_DEF_DESERIALIZE(ObTxReadSnapshot)
{
  int ret = OB_SUCCESS;
  local_read_view_.reset();
  LST_DO_CODE(OB_UNIS_DECODE, valid_, core_, source_, uncertain_bound_, has_write_state_, committed_);
  return ret;
}

OB_DEF_SERIALIZE_SIZE(ObTxReadSnapshot)
{
  int64_t len = 0;
  LST_DO_CODE(OB_UNIS_ADD_LEN, valid_, core_, source_, uncertain_bound_, has_write_state_, committed_);
  return len;
}

int ObTxReadSnapshot::serialize_for_lob(const share::SCN &fb_snapshot, SERIAL_PARAMS) const
{
  // A persistent out-of-row LOB points to committed physical storage. Its
  // locator carries the read version, and the reader reopens it in Rust.
  if (local_read_view_ && (!is_ls_snapshot() || !is_not_in_tx_snapshot()
                           || has_write_state() || read_elr())) {
    return OB_NOT_SUPPORTED;
  }
  int ret = OB_SUCCESS;
  LST_DO_CODE(OB_UNIS_ENCODE, core_, source_, has_write_state_);
  OB_UNIS_ENCODE(fb_snapshot);
  return ret;
}

int ObTxReadSnapshot::deserialize_for_lob(share::SCN &fb_snapshot, DESERIAL_PARAMS)
{
  int ret = OB_SUCCESS;
  LST_DO_CODE(OB_UNIS_DECODE, core_, source_, has_write_state_);
  OB_UNIS_DECODE(fb_snapshot);
  if (OB_SUCC(ret)) {
    valid_ = true;
  }
  return ret;
}

int64_t ObTxReadSnapshot::get_serialize_size_for_lob(const share::SCN &fb_snapshot) const
{
  int64_t len = 0;
  LST_DO_CODE(OB_UNIS_ADD_LEN, core_, source_, has_write_state_);
  OB_UNIS_ADD_LEN(fb_snapshot);
  return len;
}

int ObTxReadSnapshot::build_snapshot_for_lob(const ObTxSnapshot &core)
{
  int ret = OB_SUCCESS;
  core_ = core;
  valid_= true;
  source_ = ObTxReadSnapshot::SRC::LS;
  return ret;
}

int ObTxReadSnapshot::build_snapshot_for_lob(
    const int64_t snapshot_version,
    const int64_t snapshot_tx_id,
    const int64_t snapshot_seq)
{
  int ret = OB_SUCCESS;
  core_.version_.convert_for_tx(snapshot_version);
  core_.tx_id_ = snapshot_tx_id;
  core_.scn_ = ObTxSEQ::cast_from_int(snapshot_seq);
  valid_ = true;
  source_ = ObTxReadSnapshot::SRC::LS;
  return ret;
}

int ObTxReadSnapshot::refresh_seq_no(const int64_t tx_seq_base)
{
  int ret = OB_SUCCESS;
  if (tx_seq_base < 0) {
    ret = OB_INVALID_ARGUMENT;
    TRANS_LOG(WARN, "tx_seq_base invalid", K(ret), K(tx_seq_base));
  } else {
    core_.scn_ = core_.scn_.clone_with_seq(ObSequence::get_max_seq_no(), tx_seq_base);
  }
  return ret;
}

ObTxSnapshot::ObTxSnapshot()
  : version_(), tx_id_(), scn_(), elr_(false) {}
ObTxSnapshot::ObTxSnapshot(const share::SCN &version)
  : version_(version), tx_id_(), scn_(), elr_(false) {}

ObTxSnapshot::~ObTxSnapshot()
{
  scn_.reset();
  elr_ = false;
}

void ObTxSnapshot::reset()
{
  version_.reset();
  tx_id_.reset();
  scn_.reset();
  elr_ = false;
}

ObTxSnapshot &ObTxSnapshot::operator=(const ObTxSnapshot &r)
{
  version_ = r.version_;
  tx_id_ = r.tx_id_;
  scn_ = r.scn_;
  elr_ = r.elr_;
  return *this;
}

ObTxReadSnapshot::ObTxReadSnapshot()
  : valid_(false),
    committed_(false),
    core_(),
    source_(SRC::INVL),
    uncertain_bound_(0),
    has_write_state_(false)
{}

ObTxReadSnapshot::~ObTxReadSnapshot()
{
  valid_ = false;
  committed_ = false;
  source_ = SRC::INVL;
  uncertain_bound_ = 0;
}

void ObTxReadSnapshot::reset()
{
  valid_ = false;
  committed_ = false;
  core_.reset();
  local_read_view_.reset();
  source_ = SRC::INVL;
  uncertain_bound_ = 0;
  has_write_state_ = false;
}

int ObTxReadSnapshot::assign(const ObTxReadSnapshot &from)
{
  int ret = OB_SUCCESS;
  valid_ = from.valid_;
  committed_ = from.committed_;
  core_ = from.core_;
  local_read_view_ = from.local_read_view_;
  source_ = from.source_;
  uncertain_bound_ = from.uncertain_bound_;
  has_write_state_ = from.has_write_state_;
  return ret;
}

void ObTxReadSnapshot::reset_write_state()
{
  has_write_state_ = false;
}

void ObTxReadSnapshot::init_local_read(
    const SCN version, std::shared_ptr<const data_plane::ILocalReadView> view)
{
  reset();
  init_ls_read(ObTxSnapshot(version));
  local_read_view_ = std::move(view);
}

void ObTxReadSnapshot::init_weak_read(const SCN snapshot)
{
  local_read_view_.reset();
  core_.version_ = snapshot;
  core_.tx_id_.reset();
  core_.scn_.reset();
  core_.elr_ = false;
  source_ = SRC::WEAK_READ_SERVICE;
  has_write_state_ = false;
  valid_ = true;
}


void ObTxReadSnapshot::init_ls_read(const ObTxSnapshot &core)
{
  local_read_view_.reset();
  core_ = core;
  source_ = SRC::LS;
  valid_ = true;
}

const char* ObTxReadSnapshot::get_source_name() const
{
  static const char* const SRC_NAME[] = { "INVALID", "GTS", "LOCAL", "WEAK_READ", "USER_SPECIFIED", "NONE" };
  return SRC_NAME[(int)source_];
}

} // namespace transaction
} // namespace oceanbase
