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

#ifndef OCEANBASE_STORAGE_OB_LOB_HANDLER_H_
#define OCEANBASE_STORAGE_OB_LOB_HANDLER_H_

#include "storage/lob/ob_lob_access_param.h"
#include "storage/lob/ob_lob_meta.h"
#include "storage/lob/ob_lob_meta_manager.h"

namespace oceanbase
{
namespace common
{
struct ObLobDiffHeader;
}

namespace storage
{

class ObLobMetaManager;
class ObLobOutRowQueryIter;

class ObLobQueryBaseHandler
{
public:
  ObLobQueryBaseHandler(ObLobAccessParam &param):
    is_inited_(false),
    param_(param),
    lob_meta_mngr_(nullptr)
  {}

  int execute();

protected:
  virtual int do_execute() = 0;
  int init_base(ObLobMetaManager *lob_meta_mngr);

protected:
  bool is_inited_;
  ObLobAccessParam &param_;
  ObLobMetaManager *lob_meta_mngr_;

};

// one query handler corresponds to one interface in lob manager

class ObLobQueryIterHandler : public ObLobQueryBaseHandler
{
public:
  ObLobQueryIterHandler(ObLobAccessParam &param) :
    ObLobQueryBaseHandler(param),
    result_(nullptr)
  {}

  int init(ObLobMetaManager *lob_meta_mngr);

protected:
  virtual int do_execute();

public:
  ObLobOutRowQueryIter *result_;

private:
  DISALLOW_COPY_AND_ASSIGN(ObLobQueryIterHandler);
};

class ObLobQueryDataHandler : public ObLobQueryBaseHandler
{
public:
  ObLobQueryDataHandler(ObLobAccessParam &param, ObString &data_buffer) :
    ObLobQueryBaseHandler(param),
    result_(data_buffer)
  {}

  int init(ObLobMetaManager *lob_meta_mngr);

protected:
  virtual int do_execute();

private:
  int write_data_to_buffer(ObString &buffer, ObString &data);

public:
   ObString &result_;
  
private:
  DISALLOW_COPY_AND_ASSIGN(ObLobQueryDataHandler);
};

class ObLobQueryLengthHandler : public ObLobQueryBaseHandler
{
public:
  ObLobQueryLengthHandler(ObLobAccessParam &param) :
    ObLobQueryBaseHandler(param),
    result_(0)
  {}

  int init(ObLobMetaManager *lob_meta_mngr);

protected:
  virtual int do_execute();

public:
  uint64_t result_;
  
private:
  DISALLOW_COPY_AND_ASSIGN(ObLobQueryLengthHandler);

};

}  // storage
}  // oceanbase

#endif  // OCEANBASE_STORAGE_OB_LOB_HANDLER_H_
