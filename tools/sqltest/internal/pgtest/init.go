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

package pgtest

import (
	"context"
	"fmt"
	"io"
	"os"
	"strings"
	"time"
)

// Initialize uses a separate connection for each SQL file.
func Initialize(ctx context.Context, cfg Config, files []string) error {
	for _, path := range files {
		data, err := os.ReadFile(path)
		if err != nil {
			return err
		}
		conn, err := openSession(ctx, cfg)
		if err != nil {
			return err
		}
		in := reader{input: strings.ReplaceAll(string(data), "\r\n", "\n"), line: 1}
		delimiter := ";"
		for {
			first := strings.TrimSpace(in.input[:lineEnd(in.input)])
			if first == "" || comment(first) {
				if in.input == "" {
					break
				}
				in.consume(lineEnd(in.input))
				continue
			}
			fields := strings.Fields(first)
			if strings.EqualFold(fields[0], "delimiter") {
				if len(fields) != 2 {
					err = fmt.Errorf("invalid delimiter at line %d", in.line)
					break
				}
				delimiter = fields[1]
				in.consume(lineEnd(in.input))
				continue
			}
			var item statement
			item, err = in.next(delimiter)
			if err == io.EOF {
				err = nil
				break
			}
			if err == nil {
				args := strings.Fields(item.text)
				if len(args) == 3 && strings.EqualFold(args[0], "system") && args[1] == "sleep" {
					var d time.Duration
					d, err = time.ParseDuration(args[2] + "s")
					if err == nil {
						select {
						case <-ctx.Done():
							err = ctx.Err()
						case <-time.After(d):
						}
					}
				} else {
					err = conn.Exec(ctx, item.text).Close()
				}
			}
			if err != nil {
				err = fmt.Errorf("line %d: %w", item.line, err)
				break
			}
		}
		closeErr := conn.Close()
		if err != nil {
			return fmt.Errorf("%s: %w", path, err)
		}
		if closeErr != nil {
			return closeErr
		}
	}
	return nil
}
