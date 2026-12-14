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
	"bytes"
	"context"
	"errors"
	"fmt"
	"syscall"
)

type runner struct {
	instance *instance
	sessions map[string]*session
	current  string
	output   bytes.Buffer
}

func executeCase(ctx context.Context, binary, dir string, port int, script []step) (actual []byte, err error) {
	db, err := initInstance(ctx, binary, dir, port)
	if err != nil {
		return nil, err
	}
	r := runner{instance: db, sessions: make(map[string]*session)}
	defer func() {
		if db.process != nil {
			err = errors.Join(err, r.stop(ctx, syscall.SIGTERM))
		}
	}()
	if err := r.start(ctx); err != nil {
		return nil, err
	}
	for _, stmt := range script {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		if err := r.run(ctx, stmt); err != nil {
			return nil, fmt.Errorf("%d: %w", stmt.line, err)
		}
	}
	for name, s := range r.sessions {
		if s.pending != nil {
			return nil, fmt.Errorf("session %q has an unreaped request", name)
		}
	}
	return r.output.Bytes(), ctx.Err()
}

func (r *runner) connect(ctx context.Context, name string) error {
	if r.sessions[name] != nil {
		return fmt.Errorf("duplicate session %q", name)
	}
	s, err := connect(ctx, r.instance.port)
	if err != nil {
		return fmt.Errorf("connect %q: %w", name, err)
	}
	r.sessions[name] = s
	r.current = name
	return nil
}

func (r *runner) start(ctx context.Context) error {
	if err := r.instance.start(ctx); err != nil {
		return err
	}
	return r.connect(ctx, "default")
}

func (r *runner) stop(ctx context.Context, sig syscall.Signal) error {
	// Closing a live client first could roll back the transaction under test.
	err := r.instance.stop(ctx, sig)
	for name, s := range r.sessions {
		if s.expected != "" {
			err = errors.Join(err, fmt.Errorf("session %q did not reap expected SQLSTATE %s", name, s.expected))
		}
		// The server has exited. A broken pipe on Terminate is expected.
		_ = s.conn.Close(ctx)
	}
	clear(r.sessions)
	r.current = ""
	return err
}

func (r *runner) run(ctx context.Context, stmt step) error {
	if stmt.command == "start" {
		return r.start(ctx)
	}
	if r.instance.process == nil {
		return errors.New("instance is stopped, use --start")
	}
	switch stmt.command {
	case "kill":
		return r.stop(ctx, syscall.SIGKILL)
	case "shutdown":
		return r.stop(ctx, syscall.SIGTERM)
	case "connect":
		return r.connect(ctx, stmt.text)
	case "switch", "disconnect":
		name := stmt.text
		s := r.sessions[name]
		if s == nil {
			return fmt.Errorf("unknown session %q", name)
		}
		if stmt.command == "switch" {
			r.current = name
			return nil
		}
		if s.pending != nil {
			return fmt.Errorf("session %q has a pending request", name)
		}
		delete(r.sessions, name)
		if name == r.current {
			r.current = ""
		}
		return s.conn.Close(ctx)
	default:
		s := r.sessions[r.current]
		if s == nil {
			return errors.New("no current session, use --switch or --connect")
		}
		if err := s.execute(ctx, stmt, &r.output); err != nil {
			return fmt.Errorf("session %q: %w", r.current, err)
		}
		return nil
	}
}
