package main

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"syscall"
	"time"
)

type instance struct {
	endpoint endpoint
	cmd      *exec.Cmd
	done     chan struct{}
	exitErr  error
	logPath  string
}

// openInstance starts SeekDB in a fresh caller-owned directory and waits for
// its listener log. The matching log prevents running a case against another
// server if it takes the selected port before SeekDB binds it.
func openInstance(ctx context.Context, binary, dir string) (_ *instance, err error) {
	listener, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		return nil, err
	}
	port := listener.Addr().(*net.TCPAddr).Port
	defer listener.Close()

	data := filepath.Join(dir, "instance")
	if err := os.Mkdir(data, 0700); err != nil {
		return nil, err
	}
	init := exec.CommandContext(ctx, binary, "init", "--listen-address=127.0.0.1", "--pg-port="+strconv.Itoa(port))
	init.Dir = data
	if output, err := init.CombinedOutput(); err != nil {
		return nil, fmt.Errorf("initialize SeekDB in %s: %w\n%s", data, err, output)
	}

	logPath := filepath.Join(dir, "console.log")
	log, err := os.OpenFile(logPath, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0600)
	if err != nil {
		return nil, err
	}
	defer log.Close()
	cmd := exec.Command(binary)
	cmd.Dir = data
	cmd.Env = setEnv(os.Environ(), "SEEKDB_ROOT_PASSWORD", "")
	cmd.Stdout, cmd.Stderr = log, log
	if err := listener.Close(); err != nil {
		return nil, err
	}
	if err := cmd.Start(); err != nil {
		return nil, err
	}

	server := &instance{
		endpoint: endpoint{host: "127.0.0.1", port: port, user: "root", database: "test", sslmode: "disable"},
		cmd:      cmd,
		done:     make(chan struct{}),
		logPath:  logPath,
	}
	go func() {
		server.exitErr = cmd.Wait()
		close(server.done)
	}()
	defer func() {
		if err != nil {
			err = errors.Join(err, server.close())
		}
	}()

	ready := []byte(fmt.Sprintf("listening on 127.0.0.1:%d\n", port))
	ticker := time.NewTicker(25 * time.Millisecond)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return nil, fmt.Errorf("wait for SeekDB: %w, see %s", ctx.Err(), logPath)
		case <-server.done:
			return nil, fmt.Errorf("SeekDB exited before listening, see %s", logPath)
		case <-ticker.C:
			output, err := os.ReadFile(logPath)
			if err != nil {
				return nil, err
			}
			if bytes.Contains(output, ready) {
				return server, nil
			}
		}
	}
}

func (s *instance) close() error {
	select {
	case <-s.done:
		return fmt.Errorf("SeekDB exited unexpectedly (%v), see %s", s.exitErr, s.logPath)
	default:
	}
	if err := s.cmd.Process.Signal(syscall.SIGTERM); err != nil && !errors.Is(err, os.ErrProcessDone) {
		killErr := s.cmd.Process.Kill()
		<-s.done
		return errors.Join(err, killErr)
	}
	select {
	case <-s.done:
		if s.exitErr != nil {
			return fmt.Errorf("SeekDB shutdown: %w, see %s", s.exitErr, s.logPath)
		}
		return nil
	case <-time.After(5 * time.Second):
		killErr := s.cmd.Process.Kill()
		<-s.done
		return errors.Join(fmt.Errorf("SeekDB shutdown timed out, see %s", s.logPath), killErr)
	}
}
