//go:build !unix

package storage

// syncDir is a no-op on non-Unix platforms (e.g. Windows, where Sync() on a
// directory handle returns ERROR_ACCESS_DENIED).
func syncDir(_ string) error {
	return nil
}
