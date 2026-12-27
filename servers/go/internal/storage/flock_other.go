//go:build !unix && !windows

package storage

import "os"

func lockFile(_ *os.File) error {
	return nil
}
