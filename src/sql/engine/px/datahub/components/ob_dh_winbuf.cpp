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

#define USING_LOG_PREFIX SQL_ENG
#include "sql/engine/ob_sql_workarea_allocator.h"
#include "sql/engine/px/ob_px_util.h"
#include "sql/engine/basic/ob_chunk_store_util.h"
#include "sql/engine/px/datahub/components/ob_dh_winbuf.h"

using namespace oceanbase::sql;
using namespace oceanbase::common;

#define UNLIMITED_MEM 0

ObWinbufWholeMsg::ObWinbufWholeMsg()
  : ready_state_(0), is_empty_(true),
    datum_store_("PXDhWinbuf", &get_workarea_backing_allocator())
{}

int ObWinbufPieceMsgListener::on_message(
    ObWinbufPieceMsgCtx &ctx,
    common::ObIArray<ObPxSqcMeta> &sqcs,
    const ObWinbufPieceMsg &pkt)
{
  int ret = OB_SUCCESS;
  if (pkt.op_id_ != ctx.op_id_) {
    ret = OB_ERR_UNEXPECTED;
    LOG_WARN("unexpected piece msg", K(pkt), K(ctx));
  } else if (ctx.received_ >= ctx.task_cnt_) {
    ret = OB_ERR_UNEXPECTED;
    LOG_WARN("should not receive any more pkt. already get all pkt expected",
             K(pkt), K(ctx));
  } else if (pkt.is_end_) {
    /*do nothing*/
  } else {
    if (!ctx.whole_msg_.datum_store_.is_inited() && OB_FAIL(ctx.whole_msg_.datum_store_.init(
        UNLIMITED_MEM, common::ObCtxIds::WORK_AREA, "PXDhWinbuf", false))) {
    } else if (OB_FAIL(ctx.whole_msg_.datum_store_.add_row(*pkt.datum_row_))) {
    }
  }
  if (OB_SUCC(ret)) {
     ctx.received_++;
  }
  // Already received all pieces, send sqc whole
  // Each sqc broadcasts to its respective task
  if (OB_SUCC(ret) && ctx.received_ == ctx.task_cnt_) {
    if (OB_FAIL(ctx.send_whole_msg(sqcs))) {
    }
    IGNORE_RETURN ctx.reset_resource();
  }
  return ret;
}

int ObWinbufPieceMsgCtx::alloc_piece_msg_ctx(const ObWinbufPieceMsg &pkt,
                                             ObPxCoordInfo &,
                                             ObExecContext &ctx,
                                             int64_t task_cnt,
                                             ObPieceMsgCtx *&msg_ctx)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(ctx.get_my_session()) ||
      OB_ISNULL(ctx.get_physical_plan_ctx())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    void *buf = ctx.get_allocator().alloc(sizeof(ObWinbufPieceMsgCtx));
    if (OB_ISNULL(buf)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else {
      msg_ctx = new (buf) ObWinbufPieceMsgCtx(pkt.op_id_, task_cnt,
          ctx.get_physical_plan_ctx()->get_timeout_timestamp());
    }
  }
  return ret;
}

int ObWinbufPieceMsgCtx::send_whole_msg(common::ObIArray<ObPxSqcMeta> &sqcs)
{
  int ret = OB_SUCCESS;
  whole_msg_.op_id_ = op_id_;
  whole_msg_.is_empty_ = (!whole_msg_.datum_store_.is_inited());
  ARRAY_FOREACH_X(sqcs, idx, cnt, OB_SUCC(ret)) {
    dtl::ObDtlChannel *ch = sqcs.at(idx).get_qc_channel();
    if (OB_ISNULL(ch)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(ch->send(whole_msg_, timeout_ts_))) {
    } else if (OB_FAIL(ch->flush(true, false))) {
    } else {
    }
  }
  if (OB_SUCC(ret) && OB_FAIL(ObPxChannelUtil::sqcs_channles_asyn_wait(sqcs))) {
  }
  return ret;
}

void ObWinbufPieceMsgCtx::reset_resource()
{
  whole_msg_.reset();
  received_ = 0;
}

// Keep the Datum discriminator in the version 1 DTL message layout.
OB_DEF_SERIALIZE(ObWinbufPieceMsg)
{
  const bool is_datum = true;
  int ret = ObDatahubPieceMsg::serialize(buf, buf_len, pos);
  if (OB_SUCC(ret)) {
    LST_DO_CODE(OB_UNIS_ENCODE, is_end_, is_datum, col_count_, row_size_, payload_len_);
    if (OB_SUCC(ret)) {
      if (row_size_ > 0) {
        if (OB_ISNULL(datum_row_) || row_size_ != datum_row_->row_size_
            || row_size_ < sizeof(ObChunkDatumStore::StoredRow) ||
               payload_len_ < 0) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          MEMCPY(buf + pos, datum_row_->payload_, payload_len_);
          common::ObDatum *cells = reinterpret_cast<common::ObDatum *>(buf + pos);
          for (int i = 0; i < datum_row_->cnt_; ++i) {
            ObChunkStoreUtil::pointer_to_offset(*(const char **)&cells[i].ptr_, datum_row_->payload_);
          }
          pos += payload_len_;
        }
      }
    }
  }
  return ret;
}

OB_DEF_DESERIALIZE(ObWinbufPieceMsg)
{
  bool is_datum = false;
  int ret = ObDatahubPieceMsg::deserialize(buf, data_len, pos);
  if (OB_SUCC(ret)) {
    LST_DO_CODE(OB_UNIS_DECODE, is_end_, is_datum, col_count_);
    if (OB_FAIL(ret)) {
    } else if (!is_datum) {
      ret = OB_DESERIALIZE_ERROR;
    } else {
      OB_UNIS_DECODE(row_size_);
      OB_UNIS_DECODE(payload_len_);
      if (OB_SUCC(ret) && row_size_ > 0) {
        char *datum_row_ptr = NULL;
        if (OB_ISNULL(datum_row_ptr = static_cast<char *>(deseria_allocator_.alloc(
              row_size_)))) {
          ret = OB_ALLOCATE_MEMORY_FAILED;
        } else {
          datum_row_ = new(datum_row_ptr) ObChunkDatumStore::StoredRow();
          datum_row_->row_size_ = row_size_;
          datum_row_->cnt_ = col_count_;
          if (pos + payload_len_ > data_len) {
            ret = OB_SIZE_OVERFLOW;
          } else {
            MEMCPY(datum_row_->payload_, buf + pos, payload_len_);
            common::ObDatum *cells = reinterpret_cast<common::ObDatum *>(datum_row_->payload_);
            for (int64_t i = 0; i < datum_row_->cnt_; ++i) {
              ObChunkStoreUtil::offset_to_pointer(*(const char **)&cells[i].ptr_, datum_row_->payload_);
            }
            pos += payload_len_;
          }
        }
      }
    }
  }
  return ret;
}

OB_DEF_SERIALIZE_SIZE(ObWinbufPieceMsg)
{
  const bool is_datum = true;
  int64_t len = ObDatahubPieceMsg::get_serialize_size();
  LST_DO_CODE(OB_UNIS_ADD_LEN, is_end_, is_datum, col_count_, row_size_, payload_len_);
  len += payload_len_ > 0 ? payload_len_ : 0;
  return len;
}

OB_DEF_DESERIALIZE(ObWinbufWholeMsg)
{
  bool is_datum = false;
  int ret = ObDatahubWholeMsg::deserialize(buf, data_len, pos);
  if (OB_SUCC(ret)) {
    LST_DO_CODE(OB_UNIS_DECODE, is_empty_, is_datum);
    if (OB_FAIL(ret)) {
    } else if (!is_datum) {
      ret = OB_DESERIALIZE_ERROR;
    } else if (!is_empty_) {
      LST_DO_CODE(OB_UNIS_DECODE, datum_store_);
    }
  }
  return ret;
}

OB_DEF_SERIALIZE(ObWinbufWholeMsg)
{
  const bool is_datum = true;
  int ret = ObDatahubWholeMsg::serialize(buf, buf_len, pos);
  if (OB_SUCC(ret)) {
    LST_DO_CODE(OB_UNIS_ENCODE, is_empty_, is_datum);
    if (!is_empty_) {
      LST_DO_CODE(OB_UNIS_ENCODE, datum_store_);
    }
  }
  return ret;
}

OB_DEF_SERIALIZE_SIZE(ObWinbufWholeMsg)
{
  const bool is_datum = true;
  int64_t len = ObDatahubWholeMsg::get_serialize_size();
  LST_DO_CODE(OB_UNIS_ADD_LEN, is_empty_, is_datum);
  if (!is_empty_) {
    LST_DO_CODE(OB_UNIS_ADD_LEN, datum_store_);
  }
  return len;
}

int ObWinbufWholeMsg::assign(const ObWinbufWholeMsg &other)
{
  int ret = OB_SUCCESS;
  ready_state_ = other.ready_state_;
  is_empty_ = other.is_empty_;
  if (!is_empty_) {
    datum_store_.reset();
    const int64_t mem_limit = other.datum_store_.get_mem_limit();
    const int64_t ctx_id = other.datum_store_.get_mem_ctx_id();
    const char *label = other.datum_store_.get_label();
    if (OB_FAIL(datum_store_.init(mem_limit, ctx_id, label, false))) {
    } else if (OB_FAIL(datum_store_.append_datum_store(other.datum_store_))) {
    }
  }
  return ret;
}
