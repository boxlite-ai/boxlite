package boxlite

import (
	"errors"
	"os"
	"path/filepath"
	"strings"

	"golang.org/x/sys/unix"
)

// The parent lock makes creating a stage and taking its lifetime lock atomic to
// other Runners reconciling the same directory. The kernel releases both on exit.
func lockStageDir(path string, nonblocking bool) (*os.File, error) {
	directory, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	operation := unix.LOCK_EX
	if nonblocking {
		operation |= unix.LOCK_NB
	}
	if err := unix.Flock(int(directory.Fd()), operation); err != nil {
		directory.Close()
		return nil, err
	}
	return directory, nil
}

func reconcileDownloads(root string) error {
	if err := os.MkdirAll(root, 0700); err != nil {
		return err
	}
	parent, err := lockStageDir(root, false)
	if err != nil {
		return err
	}
	defer parent.Close()
	entries, err := parent.ReadDir(-1)
	if err != nil {
		return err
	}
	for _, entry := range entries {
		if !entry.IsDir() || !strings.HasPrefix(entry.Name(), "stage-") {
			continue
		}
		path := filepath.Join(root, entry.Name())
		dir, err := lockStageDir(path, true)
		if errors.Is(err, unix.EWOULDBLOCK) || errors.Is(err, os.ErrNotExist) {
			continue
		}
		if err != nil {
			return err
		}
		err = errors.Join(os.RemoveAll(path), dir.Close())
		if err != nil {
			return err
		}
	}
	return nil
}

func newDownloadStage(root string) (string, func(), error) {
	parent, err := lockStageDir(root, false)
	if err != nil {
		return "", nil, err
	}
	defer parent.Close()
	dir, err := os.MkdirTemp(root, "stage-")
	if err != nil {
		return "", nil, err
	}
	lock, err := lockStageDir(dir, false)
	if err != nil {
		os.RemoveAll(dir)
		return "", nil, err
	}
	cleanup := func() {
		defer lock.Close()
		os.RemoveAll(dir)
	}
	path := filepath.Join(dir, "payload")
	file, err := os.OpenFile(path, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0600)
	if err == nil {
		err = file.Close()
	}
	if err != nil {
		cleanup()
		return "", nil, err
	}
	return path, cleanup, nil
}
