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

// An instance owns one data directory across all starts in a case.
type instance struct {
	binary  string
	dir     string
	port    int
	starts  int
	process *process
}

type process struct {
	cmd     *exec.Cmd
	done    chan struct{}
	exitErr error
	logPath string
}

// A worker keeps its port across restarts, even while its server is stopped.
// Keep all probes open until the OS has assigned a distinct port to each worker.
func workerPorts(count int) ([]int, error) {
	ports := make([]int, count)
	for i := range ports {
		listener, err := net.Listen("tcp4", "127.0.0.1:0")
		if err != nil {
			return nil, err
		}
		defer listener.Close()
		ports[i] = listener.Addr().(*net.TCPAddr).Port
	}
	return ports, nil
}

func initInstance(ctx context.Context, binary, dir string, port int) (*instance, error) {
	data := filepath.Join(dir, "instance")
	if err := os.Mkdir(data, 0700); err != nil {
		return nil, err
	}
	init := exec.CommandContext(ctx, binary, "init", "--listen-address=127.0.0.1", "--pg-port="+strconv.Itoa(port))
	init.Dir = data
	if output, err := init.CombinedOutput(); err != nil {
		return nil, fmt.Errorf("initialize SeekDB in %s: %w\n%s", data, err, output)
	}
	return &instance{binary: binary, dir: data, port: port}, nil
}

func (s *instance) start(ctx context.Context) error {
	if s.process != nil {
		return errors.New("instance is already running")
	}
	s.starts++
	// Never match a listener message from a previous start.
	path := filepath.Join(filepath.Dir(s.dir), fmt.Sprintf("console-%d.log", s.starts))
	log, err := os.OpenFile(path, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0600)
	if err != nil {
		return err
	}
	defer log.Close()
	cmd := exec.Command(s.binary)
	cmd.Dir = s.dir
	cmd.Env = append(os.Environ(), "SEEKDB_ROOT_PASSWORD=")
	cmd.Stdout, cmd.Stderr = log, log
	if err := cmd.Start(); err != nil {
		return err
	}
	p := &process{cmd: cmd, done: make(chan struct{}), logPath: path}
	s.process = p
	go func() {
		p.exitErr = cmd.Wait()
		close(p.done)
	}()

	ready := []byte(fmt.Sprintf("listening on 127.0.0.1:%d\n", s.port))
	ticker := time.NewTicker(25 * time.Millisecond)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return fmt.Errorf("wait for SeekDB: %w, see %s", ctx.Err(), path)
		case <-p.done:
			s.process = nil
			return fmt.Errorf("SeekDB exited before listening (%v), see %s", p.exitErr, path)
		case <-ticker.C:
			output, err := os.ReadFile(path)
			if err != nil {
				return err
			}
			if bytes.Contains(output, ready) {
				return nil
			}
		}
	}
}

func (s *instance) stop(ctx context.Context, sig syscall.Signal) error {
	p := s.process
	if p == nil {
		return errors.New("instance is stopped")
	}
	s.process = nil
	select {
	case <-p.done:
		return fmt.Errorf("SeekDB exited unexpectedly (%v), see %s", p.exitErr, p.logPath)
	default:
	}
	err := p.cmd.Process.Signal(sig)
	if err == nil {
		select {
		case <-p.done:
			if sig == syscall.SIGTERM && p.exitErr == nil {
				return nil
			}
			status := p.cmd.ProcessState.Sys().(syscall.WaitStatus)
			if sig == syscall.SIGKILL && status.Signaled() && status.Signal() == sig {
				return nil
			}
			return fmt.Errorf("expected %s, got %s, see %s", sig, p.cmd.ProcessState, p.logPath)
		case <-ctx.Done():
			err = ctx.Err()
		case <-time.After(5 * time.Second):
			err = errors.New("SeekDB shutdown timed out")
		}
	}
	killErr := p.cmd.Process.Kill()
	<-p.done
	return errors.Join(err, killErr)
}
