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

#ifndef OCEABASE_STORAGE_OB_LOB_PERSISTENT_ITERATOR_
#define OCEABASE_STORAGE_OB_LOB_PERSISTENT_ITERATOR_
#include "storage/blocksstable/ob_datum_row_iterator.h"
#include "storage/lob/ob_lob_util.h"
#include "storage/lob/ob_lob_meta.h"

#include "common/row/ob_row_iterator.h"
#include "storage/lob/ob_lob_util.h"
#include "storage/lob/ob_lob_meta.h"

namespace oceanbase
{
namespace storage
{

class ObPersistentLobApator;
class ObLobMetaInfo;

class ObLobMetaBaseIterator
{
protected:
  ObLobMetaBaseIterator():
    main_tablet_id_(),
    lob_meta_tablet_id_(),
    lob_piece_tablet_id_(),
    rowkey_objs_(),
    seq_id_local_buf_(0),
    scan_param_(),
    row_iter_(nullptr),
    adaptor_(nullptr)
  {}

  virtual ~ObLobMetaBaseIterator() {}


protected:
  int build_rowkey_range(ObLobAccessParam &param, ObRowkey &min_row_key, ObRowkey &max_row_key, ObNewRange &range);
  int build_rowkey_range(ObLobAccessParam &param, ObObj key_objs[4], ObNewRange &range);
  int build_rowkey(ObLobAccessParam &param, ObObj key_objs[4], ObString &seq_id, ObNewRange &range);
  int build_rowkey(ObLobAccessParam &param, ObObj key_objs[4], ObNewRange &range);
  int build_range(ObLobAccessParam &param, ObObj key_objs[4], ObNewRange &range);


  int scan(ObLobAccessParam &param, const bool is_get, ObIAllocator *stmt_allocator, ObIAllocator *scan_allocator);
  int rescan(ObLobAccessParam &param);
  int revert_scan_iter();

public:
  VIRTUAL_TO_STRING_KV(
      K_(main_tablet_id),
      K_(lob_meta_tablet_id),
      K_(lob_piece_tablet_id),
      K(rowkey_objs_[0]), K(rowkey_objs_[1]), K(rowkey_objs_[3]), K(rowkey_objs_[3]),
      K_(seq_id_local_buf),
      K_(scan_param),
      KP_(row_iter),
      KPC_(row_iter),
      KP_(adaptor));

protected:
  // tablet id of main table
  ObTabletID main_tablet_id_;
  ObTabletID lob_meta_tablet_id_;

  // not used, just for check
  ObTabletID lob_piece_tablet_id_;

  // rowkey for scan range
  ObObj rowkey_objs_[4];

  // used for single get
  uint32_t seq_id_local_buf_;
  ObTableScanParam scan_param_;
  // lob meta tablet scan iter
  // must be released by calling access service revert_scan_iter
  ObNewRowIterator *row_iter_;
  ObPersistentLobApator *adaptor_;

};

class ObLobMetaIterator : public ObLobMetaBaseIterator
{
public:
  ObLobMetaIterator(const ObLobAccessCtx *access_ctx):
    ObLobMetaBaseIterator(),
    scan_allocator_("LobScan", OB_MALLOC_NORMAL_BLOCK_SIZE),
    access_ctx_(access_ctx)
  {}

  virtual ~ObLobMetaIterator() { reset(); }

  int reset();
  int open(ObLobAccessParam &param, ObPersistentLobApator* adaptor, ObIAllocator *scan_allocator);
  int rescan(ObLobAccessParam &param);
  int get_next_row(ObLobMetaInfo &row);

  const ObLobAccessCtx* get_access_ctx() const { return access_ctx_; }

public:
  INHERIT_TO_STRING_KV("ObLobMetaBaseIterator", ObLobMetaBaseIterator,
      KP(this), KP_(access_ctx));

private:
  ObArenaAllocator scan_allocator_;
  const ObLobAccessCtx *access_ctx_;

  DISALLOW_COPY_AND_ASSIGN(ObLobMetaIterator);

};

class ObLobMetaSingleGetter : ObLobMetaBaseIterator
{
public:
  ObLobMetaSingleGetter():
     ObLobMetaBaseIterator(),
     param_(nullptr)
  {}

  ~ObLobMetaSingleGetter() { reset(); }

  int reset();

  int open(ObLobAccessParam &param, ObPersistentLobApator* lob_adatper);

  /**
   * currently only used by json partial update
   * 
   * DONOT use other situation
   * 
   * get idx lob meta info
  */
  int get_next_row(int idx, ObLobMetaInfo &info);
  int get_next_row(ObString &seq_id, ObLobMetaInfo &info);

public:
  INHERIT_TO_STRING_KV("ObLobMetaBaseIterator", ObLobMetaBaseIterator,
      KP(this), KPC_(param));

private:
  ObLobAccessParam *param_;

  DISALLOW_COPY_AND_ASSIGN(ObLobMetaSingleGetter);

};

} // storage
} // oceanbase

#endif
