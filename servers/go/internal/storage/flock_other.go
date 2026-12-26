//go:build !unix

package storage

import "os"

func lockFile(_ *os.File) error {
	return nil
}
