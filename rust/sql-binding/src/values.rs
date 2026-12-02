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

use crate::BindError;

pub(crate) struct RowLayout {
    pub width: usize,
    pub valid_rows: usize,
    pub error: Option<BindError<i32>>,
}

pub(crate) fn bind_rows(
    widths: impl Iterator<Item = usize>,
    target_width: Option<usize>,
    max_columns: usize,
) -> RowLayout {
    let mut widths = widths.peekable();
    let width = widths.peek().copied().unwrap_or(0);
    let mut valid_rows = 0;
    for count in widths {
        let error = if count == 0 {
            BindError::EmptyValuesRow
        } else if target_width.is_some_and(|target| count != target) {
            BindError::ValuesTargetColumnCount(valid_rows + 1)
        } else if count > max_columns {
            BindError::TooManyValuesColumns
        } else if count != width {
            // Standalone VALUES reports the first row's width as the diagnostic position.
            BindError::ValuesTargetColumnCount(width)
        } else {
            valid_rows += 1;
            continue;
        };
        return RowLayout { width, valid_rows, error: Some(error) };
    }
    RowLayout { width, valid_rows, error: None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_layout_preserves_the_valid_prefix_and_diagnostic_position() {
        let widths = [3, 3, 1, 5];
        let standalone = bind_rows(widths.into_iter(), None, 4);
        assert_eq!((standalone.width, standalone.valid_rows), (3, 2));
        assert!(matches!(standalone.error, Some(BindError::ValuesTargetColumnCount(3))));
        let aliased = bind_rows([3, 1, 5].into_iter(), Some(3), 4);
        assert_eq!(aliased.valid_rows, 1);
        assert!(matches!(aliased.error, Some(BindError::ValuesTargetColumnCount(2))));
        assert!(matches!(bind_rows([0].into_iter(), Some(1), 4).error, Some(BindError::EmptyValuesRow)));
        assert!(matches!(bind_rows([5].into_iter(), None, 4).error, Some(BindError::TooManyValuesColumns)));
        let valid = bind_rows([4, 4].into_iter(), None, 4);
        assert_eq!((valid.width, valid.valid_rows), (4, 2));
        assert!(valid.error.is_none());
    }
}
