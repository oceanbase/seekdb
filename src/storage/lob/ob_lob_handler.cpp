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
#include "ob_lob_handler.h"
#include "storage/lob/ob_lob_persistent_iterator.h"
#include "storage/lob/ob_lob_retry.h"
#include "storage/lob/ob_lob_iterator.h"
#include "storage/lob/ob_lob_write_buffer.h"

namespace oceanbase
{
namespace storage
{
using common::ObLobDiff;
using common::ObLobDiffHeader;

/*************ObLobQueryBaseHandler*****************/

int ObLobQueryBaseHandler::init_base(ObLobMetaManager *lob_meta_mngr)
{
  int ret = OB_SUCCESS;
  if (param_.lob_locator_ != nullptr && !param_.lob_locator_->is_persist_lob()) {
    ret = OB_NOT_IMPLEMENT;
  } else if (!param_.lob_common_->is_init_) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(param_.lob_data_ = reinterpret_cast<ObLobData*>(param_.lob_common_->buffer_))) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    lob_meta_mngr_ = lob_meta_mngr;
  }
  return ret;
}

int ObLobQueryBaseHandler::execute()
{
  int ret = OB_SUCCESS;
  int tmp_ret = OB_SUCCESS;
  int64_t retry_cnt = 0;
  bool is_continue = true;
  do {
    if (OB_FAIL(do_execute())) {
      is_continue = false;
      if (param_.no_need_retry_) {
        LOG_INFO("no need retry", K(ret), K(is_continue), K(retry_cnt), K(param_));
        is_continue = false;
      } else if (OB_ISNULL(param_.lob_locator_)) {
        LOG_INFO("lob locator is null, so can not retry", K(ret), K(is_continue), K(retry_cnt), K(param_));
        is_continue = false;
      } else if (OB_TMP_FAIL(ObLobRetryUtil::check_need_retry(param_, ret, retry_cnt, is_continue))) {
        LOG_WARN("check_need_retry fail", K(tmp_ret), K(ret), K(is_continue), K(retry_cnt), K(param_));
        // check fail, do not retry
        is_continue = false;
      }
    } else {
      is_continue = false;
    }
    if (is_continue) {
      ++retry_cnt;
      LOG_INFO("[LOB RETRY] retry again", K(ret), K(retry_cnt), K(param_), K(param_.allocator_->total()), K(param_.allocator_->used()));
    }
  } while (is_continue);
  return ret;
}

/*************ObLobQueryIterHandler*****************/
int ObLobQueryIterHandler::init(ObLobMetaManager *lob_meta_mngr)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(init_base(lob_meta_mngr))) {
  } else {
    is_inited_ = true;
  }
  return ret;
}

int ObLobQueryIterHandler::do_execute()
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(result_ = OB_NEW(ObLobOutRowQueryIter, ObMemAttr("LobQueryIter")))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FAIL(result_->open(param_, lob_meta_mngr_))) {
  }

  if (OB_FAIL(ret) && OB_NOT_NULL(result_)) {
    result_->reset();
    OB_DELETE(ObLobOutRowQueryIter, "unused", result_);
    result_ = nullptr;
  }
  return ret;
}

/*************ObLobQueryDataHandler*****************/
int ObLobQueryDataHandler::init(ObLobMetaManager *lob_meta_mngr)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(init_base(lob_meta_mngr))) {
  } else {
    is_inited_ = true;
  }
  return ret;
}

int ObLobQueryDataHandler::do_execute()
{
  int ret = OB_SUCCESS;
  ObLobMetaScanIter meta_iter;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(lob_meta_mngr_->scan(param_, meta_iter))) {
  } else if (param_.is_full_read()) {
    meta_iter.set_not_calc_char_len(true);
    meta_iter.set_not_need_last_info(true);
  }
  
  if (OB_SUCC(ret)) {
    ObString block_data;
    while (OB_SUCC(ret)) {
      if (OB_FAIL(meta_iter.get_next_row(block_data))) {
        if (ret != OB_ITER_END) {
        }
      } else if (OB_FAIL(param_.is_timeout())) {
      } else if (OB_FAIL(write_data_to_buffer(result_, block_data))) {
      }
    }
    if (ret == OB_ITER_END) {
      ret = OB_SUCCESS;
    }
  }

  if (OB_SUCC(ret) && param_.is_full_read() && param_.byte_size_ != result_.length()) {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int ObLobQueryDataHandler::write_data_to_buffer(ObString &buffer, ObString &data)
{
  int ret = OB_SUCCESS;
  if (param_.scan_backward_ && buffer.write_front(data.ptr(), data.length()) != data.length()) {
    ret = OB_ERR_INTERVAL_INVALID;
    LOG_WARN("failed to write buffer to output_data.", K(ret), K(param_),
              K(buffer.length()), K(buffer.remain()), K(data));
  } else if (!param_.scan_backward_ && buffer.write(data.ptr(), data.length()) != data.length()) {
    ret = OB_ERR_INTERVAL_INVALID;
    LOG_WARN("failed to write buffer to output_data.", K(ret), K(param_),
              K(buffer.length()), K(buffer.remain()), K(data.length()));
  }
  return ret;
}

/*************ObLobQueryLengthHandler*****************/
int ObLobQueryLengthHandler::init(ObLobMetaManager *lob_meta_mngr)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(init_base(lob_meta_mngr))) {
  } else {
    is_inited_ = true;
  }
  return ret;
}

int ObLobQueryLengthHandler::do_execute()
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else {
    param_.offset_ = 0;
    param_.len_ = UINT64_MAX;
    if (OB_FAIL(lob_meta_mngr_->getlength(param_, result_))) {
    }
  }
  return ret;
}

} // storage
} // oceanbase
