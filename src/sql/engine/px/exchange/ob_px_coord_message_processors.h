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

#pragma once

#include "sql/dtl/ob_dtl_channel_loop.h"
#include "sql/engine/px/ob_px_dtl_proc.h"
#include "sql/engine/px/datahub/components/ob_dh_barrier.h"
#include "sql/engine/px/datahub/components/ob_dh_winbuf.h"
#include "sql/engine/px/datahub/components/ob_dh_sample.h"
#include "sql/engine/px/datahub/components/ob_dh_init_channel.h"
#include "sql/engine/px/datahub/components/ob_dh_opt_stats_gather.h"
#include "sql/engine/px/datahub/components/ob_dh_range_dist_wf.h"
#include "sql/engine/px/datahub/components/ob_dh_second_stage_reporting_wf.h"
#include "sql/engine/px/datahub/components/ob_dh_join_filter_count_row.h"

namespace oceanbase
{
namespace sql
{

class ObPxCoordMessageProcessors
{
public:
  ObPxCoordMessageProcessors(ObExecContext &exec_ctx, ObIPxCoordMsgProc &msg_proc)
    : sqc_finish_msg_proc_(exec_ctx, msg_proc),
      barrier_piece_msg_proc_(exec_ctx, msg_proc),
      winbuf_piece_msg_proc_(exec_ctx, msg_proc),
      interrupt_proc_(exec_ctx, msg_proc),
      sample_piece_msg_proc_(exec_ctx, msg_proc),
      rd_wf_piece_msg_proc_(exec_ctx, msg_proc),
      init_channel_piece_msg_proc_(exec_ctx, msg_proc),
      reporting_wf_piece_msg_proc_(exec_ctx, msg_proc),
      opt_stats_gather_piece_msg_proc_(exec_ctx, msg_proc),
      join_filter_count_row_piece_msg_proc_(exec_ctx, msg_proc)
  {}

  int setup(dtl::ObDtlChannelLoop &msg_loop, ObPxReceiveRowP &row_proc)
  {
    int ret = OB_SUCCESS;
    msg_loop.clear_all_proc();
    (void)msg_loop
        .register_processor(row_proc)
        .register_processor(sqc_finish_msg_proc_)
        .register_processor(barrier_piece_msg_proc_)
        .register_processor(winbuf_piece_msg_proc_)
        .register_processor(sample_piece_msg_proc_)
        .register_processor(rd_wf_piece_msg_proc_)
        .register_processor(init_channel_piece_msg_proc_)
        .register_processor(reporting_wf_piece_msg_proc_)
        .register_processor(opt_stats_gather_piece_msg_proc_)
        .register_processor(join_filter_count_row_piece_msg_proc_)
        .register_interrupt_processor(interrupt_proc_);
    return ret;
  }

private:
  ObPxFinishSqcResultP sqc_finish_msg_proc_;
  ObBarrierPieceMsgP barrier_piece_msg_proc_;
  ObWinbufPieceMsgP winbuf_piece_msg_proc_;
  ObPxQcInterruptedP interrupt_proc_;
  ObDynamicSamplePieceMsgP sample_piece_msg_proc_;
  ObRDWFPieceMsgP rd_wf_piece_msg_proc_;
  ObInitChannelPieceMsgP init_channel_piece_msg_proc_;
  ObReportingWFPieceMsgP reporting_wf_piece_msg_proc_;
  ObOptStatsGatherPieceMsgP opt_stats_gather_piece_msg_proc_;
  ObJoinFilterCountRowPieceMsgP join_filter_count_row_piece_msg_proc_;
};

} // namespace sql
} // namespace oceanbase
