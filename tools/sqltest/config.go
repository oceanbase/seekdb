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

package main

import (
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"

	"gopkg.in/yaml.v3"
)

type suiteConfig struct {
	ScoreDecimals       int               `yaml:"score-result-decimals"`
	SuiteScoreDecimals  map[string]int    `yaml:"suite-score-result-decimals"`
	SessionInit         map[string]string `yaml:"suite-session-sql"`
	User                string            `yaml:"user"`
	Password            string            `yaml:"password"`
	InitFiles           []string          `yaml:"init-files"`
	IgnoreTrailingSpace bool              `yaml:"ignore-trailing-space"`
}

func readSuiteConfig(root string) (suiteConfig, error) {
	cfg := suiteConfig{User: "root"}
	f, err := os.Open(filepath.Join(root, "sqltest.yaml"))
	if errors.Is(err, os.ErrNotExist) {
		return cfg, nil
	}
	if err != nil {
		return cfg, err
	}
	defer f.Close()
	decoder := yaml.NewDecoder(f)
	decoder.KnownFields(true)
	if err := decoder.Decode(&cfg); err != nil && err != io.EOF {
		return cfg, fmt.Errorf("sqltest.yaml: %w", err)
	}
	if cfg.ScoreDecimals < 0 || cfg.ScoreDecimals > 15 {
		return cfg, errors.New("sqltest.yaml: score-result-decimals must be between 0 and 15")
	}
	for suite, digits := range cfg.SuiteScoreDecimals {
		if digits < 0 || digits > 15 {
			return cfg, fmt.Errorf("sqltest.yaml: score precision for %s must be between 0 and 15", suite)
		}
	}
	var extra any
	if err := decoder.Decode(&extra); err != io.EOF {
		return cfg, fmt.Errorf("sqltest.yaml: expected a single YAML document")
	}
	return cfg, nil
}
