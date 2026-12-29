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
	"strconv"
	"strings"
	"time"

	"github.com/jackc/pgx/v5/pgproto3"
)

type wireSession struct {
	*session
	pending int
	failed  bool
}

func wireName(s string) string {
	if s == "-" {
		return ""
	}
	return s
}

func wireMessage(line string) (pgproto3.FrontendMessage, error) {
	op, args := splitCommand(line)
	fields := strings.Fields(args)
	switch op {
	case "parse":
		if len(fields) > 0 {
			name, query, _ := strings.Cut(args, " ")
			return &pgproto3.Parse{Name: wireName(name), Query: query}, nil
		}
	case "bind":
		if len(fields) >= 2 {
			b := &pgproto3.Bind{DestinationPortal: wireName(fields[0]), PreparedStatement: wireName(fields[1])}
			if len(fields) > 2 && fields[2] != "-" {
				for _, format := range strings.Split(fields[2], ",") {
					if format != "0" && format != "1" {
						return nil, scriptErrorf("bad result format %q", format)
					}
					b.ResultFormatCodes = append(b.ResultFormatCodes, int16(format[0]-'0'))
				}
			}
			if len(fields) > 3 {
				for _, param := range fields[3:] {
					var value []byte
					if param != "NULL" {
						value = []byte(param)
					}
					b.Parameters = append(b.Parameters, value)
				}
			}
			return b, nil
		}
	case "describe", "close":
		if len(fields) == 2 && (fields[0] == "S" || fields[0] == "P") {
			kind, name := fields[0][0], wireName(fields[1])
			if op == "close" {
				return &pgproto3.Close{ObjectType: kind, Name: name}, nil
			}
			return &pgproto3.Describe{ObjectType: kind, Name: name}, nil
		}
	case "execute":
		if len(fields) == 2 {
			n, err := strconv.ParseInt(fields[1], 10, 32)
			if err != nil {
				return nil, err
			}
			return &pgproto3.Execute{Portal: wireName(fields[0]), MaxRows: uint32(n)}, nil
		}
	case "q":
		return &pgproto3.Query{String: args}, nil
	case "flush", "sync", "copydone":
		if args == "" {
			switch op {
			case "flush":
				return &pgproto3.Flush{}, nil
			case "sync":
				return &pgproto3.Sync{}, nil
			default:
				return &pgproto3.CopyDone{}, nil
			}
		}
	case "copydata":
		return &pgproto3.CopyData{Data: []byte(args + "\n")}, nil
	}
	return nil, scriptErrorf("invalid --wire message %q", line)
}

func (r *interpreter) sendWire(ctx context.Context, line string) error {
	msg, err := wireMessage(line)
	if err != nil {
		return err
	}
	if r.wire == nil {
		s, err := openSession(ctx, r.config)
		if err != nil {
			return err
		}
		r.wire = &wireSession{session: s}
	}
	w := r.wire
	fmt.Fprintln(r.out, ">", line)
	f := w.Frontend()
	f.Send(msg)
	ready := false
	switch msg.(type) {
	case *pgproto3.Sync:
		ready = true
	case *pgproto3.Query:
		ready = !w.failed
	case *pgproto3.Flush:
	case *pgproto3.CopyData:
		return nil
	default:
		if !w.failed {
			w.pending++
		}
		return nil
	}
	deadline := time.Now().Add(30 * time.Second)
	if d, ok := ctx.Deadline(); ok && d.Before(deadline) {
		deadline = d
	}
	if err := w.Conn().SetDeadline(deadline); err != nil {
		return err
	}
	defer w.Conn().SetDeadline(time.Time{})
	if err := f.Flush(); err != nil {
		return err
	}
	for ready || w.pending > 0 {
		m, err := f.Receive()
		if err != nil {
			return err
		}
		frame, terminal := wireFrame(m)
		if frame != "" {
			fmt.Fprintln(r.out, frame)
		}
		switch m.(type) {
		case *pgproto3.ReadyForQuery:
			if !ready {
				return scriptErrorf("unexpected ReadyForQuery")
			}
			w.pending, w.failed = 0, false
			return nil
		case *pgproto3.ErrorResponse:
			if _, query := msg.(*pgproto3.Query); query && w.pending > 0 {
				ready = false
			}
			w.pending, w.failed = 0, true
		default:
			if terminal && w.pending > 0 {
				w.pending--
			}
		}
	}
	return nil
}

func wireFrame(m pgproto3.BackendMessage) (string, bool) {
	switch v := m.(type) {
	case *pgproto3.ParseComplete:
		return "1", true
	case *pgproto3.BindComplete:
		return "2", true
	case *pgproto3.CloseComplete:
		return "3", true
	case *pgproto3.ParameterDescription:
		return fmt.Sprint("t ", v.ParameterOIDs), false
	case *pgproto3.NoData:
		return "n", true
	case *pgproto3.RowDescription:
		fields := []string{"T"}
		for _, c := range v.Fields {
			fields = append(fields, fmt.Sprintf("%s:%d/%d", c.Name, c.DataTypeOID, c.Format))
		}
		return strings.Join(fields, " "), true
	case *pgproto3.DataRow:
		values := []string{"D"}
		for _, b := range v.Values {
			s := "NULL"
			if b != nil {
				s = strconv.QuoteToASCII(string(b))
			}
			values = append(values, s)
		}
		return strings.Join(values, " "), false
	case *pgproto3.PortalSuspended:
		return "s", true
	case *pgproto3.CommandComplete:
		return "C " + string(v.CommandTag), true
	case *pgproto3.EmptyQueryResponse:
		return "I", true
	case *pgproto3.ErrorResponse:
		return "E " + v.Code, true
	case *pgproto3.ReadyForQuery:
		return fmt.Sprintf("Z(%c)", v.TxStatus), true
	case *pgproto3.CopyInResponse:
		return "G", true
	case *pgproto3.CopyOutResponse:
		return "H", false
	case *pgproto3.CopyData:
		return "d " + strconv.QuoteToASCII(string(v.Data)), false
	case *pgproto3.CopyDone:
		return "c", false
	case *pgproto3.NoticeResponse:
		return "N " + v.Code, false
	case *pgproto3.ParameterStatus:
		return "", false
	default:
		return fmt.Sprintf("%T", m), false
	}
}
