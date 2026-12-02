// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::pin::Pin;

use sql_decimal::{MAX_PRECISION, MAX_SCALE};

use super::{ffi, service_result};
use ffi::{ProjectionDefault, ProjectionPlacement, ProjectionSource, ProjectionStorage, ProjectionWidth};

pub(super) fn apply(
    mut writer: Pin<&mut ffi::CreateTableProjectionWriter>,
    count: usize,
) -> Result<(), i32> {
    for slot in 0..count {
        let projection = ffi::read_projection(writer.as_mut(), slot);
        service_result(projection.code)?;

        if projection.source == ProjectionSource::BaseTable {
            let default = ffi::read_projection_source_default(writer.as_mut());
            service_result(default.code)?;
            if default.available && !default.generated && default.non_null {
                service_result(ffi::apply_projection_default(writer.as_mut(), ProjectionDefault::Source))?;
            }
        } else if projection.source == ProjectionSource::None
            && projection.static_scalar
            && projection.zero_eligible
        {
            service_result(ffi::apply_projection_default(writer.as_mut(), ProjectionDefault::SignedZero))?;
        }
        if projection.restore_sequence {
            continue;
        }
        let mut accuracy = projection.accuracy;
        if accuracy.decimal {
            let scale = accuracy.scale.min(i16::from(MAX_SCALE));
            accuracy.precision = accuracy.precision.wrapping_sub(accuracy.scale - scale)
                .min(i16::from(MAX_PRECISION));
            accuracy.scale = scale;
        }
        service_result(ffi::apply_projection_type(writer.as_mut(), projection.null_type, &accuracy))?;

        let target = ffi::read_projection_target(writer.as_mut());
        service_result(target.code)?;
        let placement = if !target.existing {
            ProjectionPlacement::Append
        } else if target.columns == 1 {
            ProjectionPlacement::KeepPosition
        } else {
            ProjectionPlacement::MoveToEnd
        };
        let mut edit = ffi::ProjectionEdit {
            placement,
            set_nullability: !target.existing || !target.explicit_nullability,
            nullable: true,
            default_value: ProjectionDefault::Preserve,
            width: ProjectionWidth::Unchecked,
            storage: ProjectionStorage::Preserve,
        };
        if edit.set_nullability {
            // WHERE and HAVING can refine a non-null FROM result. They cannot
            // make a nullable FROM column non-null in the new table's schema.
            let from = ffi::read_projection_nullability(&writer, false);
            service_result(from.code)?;
            if from.not_null {
                let top = ffi::read_projection_nullability(&writer, true);
                service_result(top.code)?;
                edit.nullable = !top.not_null;
            }
            edit.default_value = match projection.window {
                ffi::ProjectionWindow::Rank => ProjectionDefault::UnsignedZero,
                ffi::ProjectionWindow::Distribution => ProjectionDefault::DoubleZero,
                _ => ProjectionDefault::Preserve,
            };
        }
        if placement == ProjectionPlacement::Append && target.check_width {
            edit.storage = if target.geometry_reference {
                ProjectionStorage::CopySrs
            } else if target.hex {
                ProjectionStorage::HexAsVarchar
            } else {
                ProjectionStorage::Preserve
            };
            edit.width = if target.text_width && !target.hex {
                ProjectionWidth::Text
            } else {
                ProjectionWidth::String
            };
        }
        service_result(ffi::publish_projection(writer.as_mut(), &edit))?;
    }
    Ok(())
}
