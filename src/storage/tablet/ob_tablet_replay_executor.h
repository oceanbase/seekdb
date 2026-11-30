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
#ifndef OCEANBASE_STORAGE_TABLET_OB_TABLET_REPLAY_EXECUTOR_
#define OCEANBASE_STORAGE_TABLET_OB_TABLET_REPLAY_EXECUTOR_

#include <type_traits>
#include "lib/utility/ob_macro_utils.h"
#include "storage/meta_mem/ob_tablet_handle.h"
#include "storage/multi_data_source/mds_ctx.h"
#include "storage/tablet/ob_tablet.h"
#include "storage/tablet/ob_tablet_binding_mds_user_data.h"
#include "storage/tablet/ob_tablet_create_delete_mds_user_data.h"
#include "storage/tablet/ob_tablet_ddl_complete_mds_data.h"

namespace oceanbase
{

namespace share
{
class SCN;
}

namespace storage
{
class ObLS;
namespace mds
{
class MdsCtx;
class BufferCtx;
}
}

namespace storage
{

// Adaptation method: 
class ObTabletReplayExecutor
{
public:
  ObTabletReplayExecutor() : is_inited_(false) {}
  virtual ~ObTabletReplayExecutor() {}

  // replay on one tablet
  // @return OB_SUCCESS, replay successfully, data has written to tablet.
  // @return OB_EAGAIN, failed to replay, need retry.
  // @return OB_TABLET_NOT_EXIST, the tablet is not exist.
  // @return OB_NO_NEED_UPDATE, this log needs to be ignored.
  // @return other error codes, failed to replay.
  int execute(const share::SCN &scn, const common::ObTabletID &tablet_id);

  // check restore status before replay
  // @return OB_SUCCESS, need replay.
  // @return OB_EAGAIN, need retry.
  // @return OB_NO_NEED_UPDATE, this log needs to be ignored.
  // @return other error codes, failed to replay.
  static int replay_check_restore_status(storage::ObTabletHandle &tablet_handle, const bool update_tx_data);


protected:
  template <typename UserData>
  int replay_mds_status(storage::ObTabletHandle &tablet_handle, const UserData &user_data,
                        mds::BufferCtx &ctx, const share::SCN &scn)
  {
    return replay_to_mds_table_(tablet_handle, user_data, static_cast<mds::MdsCtx &>(ctx), scn);
  }

  template <typename UserData>
  int init_mds_status_replay(
      mds::BufferCtx &user_ctx, const share::SCN &scn, const UserData &user_data,
      mds::BufferCtx *&replay_ctx, share::SCN &replay_scn, const UserData *&replay_data)
  {
    int ret = OB_SUCCESS;
    if (OB_UNLIKELY(is_inited_)) {
      ret = OB_INIT_TWICE;
      STORAGE_LOG(WARN, "tablet create replay executor init twice", KR(ret), K_(is_inited));
    } else if (OB_UNLIKELY(!scn.is_valid())) {
      ret = OB_INVALID_ARGUMENT;
    } else {
      replay_ctx = &user_ctx;
      replay_scn = scn;
      is_inited_ = true;
      replay_data = &user_data;
    }
    return ret;
  }

  // Check whether replay updates tablet create/delete/split MDS status.
  virtual bool is_replay_update_tablet_status_() const = 0;

  // replay to the tablet
  // @return OB_SUCCESS, replay successfully, data has written to tablet.
  // @return OB_EAGAIN, failed to replay, need retry.
  // @return OB_NO_NEED_UPDATE, this log needs to be ignored.
  // @return other error codes, failed to replay.
  virtual int do_replay_(storage::ObTabletHandle &tablet_handle) = 0;

  // The ObTxDataSourceType corresponding to the multi-source data belonging to the member variable of the class ObTabletMdsData can return true
  virtual bool is_replay_update_mds_table_() const = 0;

  // Check restore status before replay.
  // Usually, you need not override this function, just use the default.
  // @return OB_SUCCESS, need replay.
  // @return OB_EAGAIN, need retry.
  // @return OB_NO_NEED_UPDATE, this log needs to be ignored.
  // @return other error codes, failed to replay.
  virtual int replay_check_restore_status_(storage::ObTabletHandle &tablet_handle);

  virtual bool replay_allow_tablet_not_exist_() { return true; }

  // only set true when replay ddl start or commit log
  virtual bool is_replay_ddl_control_log_() const { return false; }

  // not allowed to pass ObTabletCreateDeleteMdsUserData or ObTabletBindingMdsUserData
  template <typename T,
            typename U = typename std::enable_if<
                                                 !std::is_same<typename std::decay<T>::type, ObTabletCreateDeleteMdsUserData>::value
                                                 && !std::is_same<typename std::decay<T>::type, ObTabletBindingMdsUserData>::value
                                                >::type>
  int replay_to_mds_table_(
      storage::ObTabletHandle &tablet_handle,
      T &&mds,
      storage::mds::MdsCtx &ctx,
      const share::SCN &scn);

  // non template
  int replay_to_mds_table_(
      storage::ObTabletHandle &tablet_handle,
      const ObTabletCreateDeleteMdsUserData &mds,
      storage::mds::MdsCtx &ctx,
      const share::SCN &scn);
  int replay_to_mds_table_(
      storage::ObTabletHandle &tablet_handle,
      const ObTabletDDLCompleteMdsUserData &mds,
      storage::mds::MdsCtx &ctx,
      const share::SCN &scn);
  int replay_to_mds_table_(
      storage::ObTabletHandle &tablet_handle,
      const ObTabletBindingMdsUserData &mds,
      storage::mds::MdsCtx &ctx,
      const share::SCN &scn);
  template <typename K, typename V>
  int replay_to_mds_table_(
      storage::ObTabletHandle &tablet_handle,
      const K &key,
      V &&value,
      storage::mds::MdsCtx &ctx,
      const share::SCN &scn);
  template <typename K, typename V>
  int replay_remove_to_mds_table_(
      storage::ObTabletHandle &tablet_handle,
      const K &key,
      storage::mds::MdsCtx &ctx,
      const share::SCN &scn);

private:
  int check_can_skip_replay_to_mds_(
      const share::SCN &scn,
      storage::ObTabletHandle &tablet_handle,
      bool &can_skip);
  //  The replay of multi-source log modified by ObTabletCreateDeleteMdsUserData needs to be filtered by tablet_change_checkpoint_scn
  int check_can_skip_replay_(
      storage::ObLS *ls,
      const share::SCN &scn,
      bool &can_skip);

  int replay_get_tablet_(
      storage::ObLS *ls,
      const common::ObTabletID &tablet_id,
      const share::SCN &scn,
      storage::ObTabletHandle &tablet_handle);

protected:
  bool is_inited_;

  DISALLOW_COPY_AND_ASSIGN(ObTabletReplayExecutor);
};

template <typename T, typename U>
int ObTabletReplayExecutor::replay_to_mds_table_(
    storage::ObTabletHandle &tablet_handle,
    T &&mds,
    storage::mds::MdsCtx &ctx,
    const share::SCN &scn)
{
  int ret = OB_SUCCESS;
  storage::ObTablet *tablet = tablet_handle.get_obj();
  if (!is_replay_update_mds_table_()) {
    ret = OB_ERR_UNEXPECTED;
    CLOG_LOG(ERROR, "replay log do not update mds table, cannot replay to mds table", K(ret), K(tablet_handle));
  } else if (OB_ISNULL(tablet)) {
    ret = OB_ERR_UNEXPECTED;
    CLOG_LOG(WARN, "tablet should not be NULL", KR(ret));
  } else if (tablet->is_ls_inner_tablet()) {
    ret = OB_NOT_SUPPORTED;
    CLOG_LOG(WARN, "inner tablets have no mds table", KR(ret));
  } else if (OB_FAIL(tablet->replay(std::forward<T>(mds), ctx, scn))) {
  }
  return ret;
}

template <typename K, typename V>
int ObTabletReplayExecutor::replay_to_mds_table_(
    storage::ObTabletHandle &tablet_handle,
    const K &key,
    V &&value,
    storage::mds::MdsCtx &ctx,
    const share::SCN &scn)
{
  int ret = OB_SUCCESS;
  storage::ObTablet *tablet = tablet_handle.get_obj();
  if (!is_replay_update_mds_table_()) {
    ret = OB_ERR_UNEXPECTED;
    CLOG_LOG(ERROR, "replay log do not update mds table, cannot replay to mds table", K(ret), K(tablet_handle));
  } else if (OB_ISNULL(tablet)) {
    ret = OB_ERR_UNEXPECTED;
    CLOG_LOG(WARN, "tablet should not be NULL", KR(ret));
  } else if (tablet->is_ls_inner_tablet()) {
    ret = OB_NOT_SUPPORTED;
    CLOG_LOG(WARN, "inner tablets have no mds table", KR(ret));
  } else if (OB_FAIL(tablet->replay(key, std::forward<V>(value), ctx, scn))) {
  }
  return ret;
}

template <typename K, typename V>
int ObTabletReplayExecutor::replay_remove_to_mds_table_(
    storage::ObTabletHandle &tablet_handle,
    const K &key,
    storage::mds::MdsCtx &ctx,
    const share::SCN &scn)
{
  int ret = OB_SUCCESS;
  storage::ObTablet *tablet = tablet_handle.get_obj();
  if (!is_replay_update_mds_table_()) {
    ret = OB_ERR_UNEXPECTED;
    CLOG_LOG(ERROR, "replay log do not remove mds table, cannot replay to mds table", K(ret), K(tablet_handle));
  } else if (OB_ISNULL(tablet)) {
    ret = OB_ERR_UNEXPECTED;
    CLOG_LOG(WARN, "tablet should not be NULL", KR(ret));
  } else if (tablet->is_ls_inner_tablet()) {
    ret = OB_NOT_SUPPORTED;
    CLOG_LOG(WARN, "inner tablets have no mds table", KR(ret));
  } else if (OB_SUCCESS != (ret = tablet->replay_remove<K, V>(key, ctx, scn))) {
    CLOG_LOG(ERROR, "failed to do tablet replay", KR(ret));
  }
  return ret;
}

} // namespace storage
} // namespace oceanbase
#endif // OCEANBASE_STORAGE_TABLET_OB_TABLET_REPLAY_EXECUTOR_
