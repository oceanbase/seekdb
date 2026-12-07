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

// Each build variant includes these methods after defining StandbyModule::Impl.
namespace oceanbase
{
namespace standby
{

StandbyModule::StandbyModule()
  : impl_(nullptr)
{
}

StandbyModule::~StandbyModule()
{
  destroy();
}

int StandbyModule::init(const StandbyConfig &config, IStandbyHost &host)
{
  int ret = OB_SUCCESS;
  if (nullptr != impl_) {
    ret = OB_INIT_TWICE;
  } else if (OB_ISNULL(impl_ = OB_NEW(Impl, "StandbyModule"))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FAIL(impl_->init(config, host))) {
    OB_DELETE(Impl, "StandbyModule", impl_);
    impl_ = nullptr;
  }
  return ret;
}

void StandbyModule::destroy()
{
  if (nullptr != impl_) {
    impl_->destroy();
    OB_DELETE(Impl, "StandbyModule", impl_);
    impl_ = nullptr;
  }
}

int StandbyModule::prepare_storage_replay()
{
  return nullptr == impl_ ? OB_NOT_INIT : impl_->prepare_storage_replay();
}

bool StandbyModule::supports_standby() const noexcept
{
  return available_in_build();
}

bool StandbyModule::available_in_build() noexcept
{
  return Impl::supports_standby();
}

int StandbyModule::apply_storage_replay(share::ObServerRole::Role role, bool resume_promotion)
{
  return nullptr == impl_ ? OB_NOT_INIT : impl_->apply_storage_replay(role, resume_promotion);
}

int StandbyModule::activate_storage_role()
{
  return nullptr == impl_ ? OB_NOT_INIT : impl_->activate_storage_role();
}

int StandbyModule::restore_standby_catalog()
{
  return nullptr == impl_ ? OB_NOT_INIT : impl_->restore_standby_catalog();
}

int StandbyModule::prepare_service_start(bool need_bootstrap, const std::function<int()> &bootstrap_primary)
{
  return prepare_service_start(need_bootstrap, bootstrap_primary, {});
}

int StandbyModule::prepare_service_start(bool need_bootstrap, const std::function<int()> &bootstrap_primary,
    const std::function<int()> &report_bootstrap)
{
  return nullptr == impl_ ? OB_NOT_INIT : impl_->prepare_service_start(need_bootstrap, bootstrap_primary, report_bootstrap);
}

int StandbyModule::reload_config(const bool rpc_service_enabled)
{
  return nullptr == impl_ ? OB_NOT_INIT : impl_->reload_config(rpc_service_enabled);
}

int StandbyModule::start_listener()
{
  return nullptr == impl_ ? OB_NOT_INIT : impl_->start_listener();
}

int StandbyModule::start_listener(bool enabled)
{
  return nullptr == impl_ ? OB_NOT_INIT : impl_->start_listener(enabled);
}

} // namespace standby
} // namespace oceanbase
