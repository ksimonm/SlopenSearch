package model

import (
	"bufio"
	"bytes"
	"container/heap"
	"encoding/binary"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"os"
	"path/filepath"
	"runtime/debug"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"

	"github.com/klauspost/compress/s2"
)

const (
	segBlockTargetBytes = 16 * 1024
	segIDBlockDocs      = 128
	segDictBlockTerms   = 64
	segBlockCacheCap    = 4
	segMergeFanout      = 8
)

// ------------------------------------------------------------------ varint

func appendUvarint32(dst []byte, v uint32) []byte {
	for v >= 0x80 {
		dst = append(dst, byte(v)|0x80)
		v >>= 7
	}
	return append(dst, byte(v))
}

func readUvarint32(buf []byte, pos *int) (uint32, bool) {
	var val uint32
	var shift uint
	for *pos < len(buf) {
		b := buf[*pos]
		*pos++
		val |= uint32(b&0x7f) << shift
		if b < 0x80 {
			return val, true
		}
		shift += 7
		if shift >= 35 {
			return 0, false
		}
	}
	return 0, false
}

// ------------------------------------------------------------------ Bloom filter

type segBloom struct {
	bits    []uint64
	numBits uint64
}

func newSegBloom(n int) *segBloom {
	if n < 1 {
		n = 1
	}
	nb := uint64(n * 10)
	if nb%64 != 0 {
		nb += 64 - (nb % 64)
	}
	return &segBloom{bits: make([]uint64, nb/64), numBits: nb}
}

func bloomHashes(key []byte) (uint64, uint64) {
	h1 := uint64(0xcbf29ce484222325)
	h2 := uint64(0x9e3779b97f4a7c15)
	for _, b := range key {
		h1 ^= uint64(b)
		h1 *= 0x100000001b3
		h2 = (h2 + uint64(b)) * 0xbf58476d1ce4e5b9
		h2 ^= h2 >> 27
	}
	h1 ^= h1 >> 33
	h1 *= 0xff51afd7ed558ccd
	h1 ^= h1 >> 33
	h2 |= 1
	return h1, h2
}

func (b *segBloom) insert(key []byte) {
	h1, h2 := bloomHashes(key)
	for i := uint64(0); i < 7; i++ {
		bit := (h1 + i*h2) % b.numBits
		b.bits[bit/64] |= 1 << (bit % 64)
	}
}

func (b *segBloom) mayContain(key []byte) bool {
	if b == nil || b.numBits == 0 {
		return false
	}
	h1, h2 := bloomHashes(key)
	for i := uint64(0); i < 7; i++ {
		bit := (h1 + i*h2) % b.numBits
		if b.bits[bit/64]&(1<<(bit%64)) == 0 {
			return false
		}
	}
	return true
}

func (b *segBloom) writeTo(path string) error {
	f, err := os.Create(path)
	if err != nil {
		return err
	}
	defer f.Close()
	w := bufio.NewWriter(f)
	var tmp [8]byte
	binary.LittleEndian.PutUint64(tmp[:], b.numBits)
	if _, err := w.Write(tmp[:]); err != nil {
		return err
	}
	for _, word := range b.bits {
		binary.LittleEndian.PutUint64(tmp[:], word)
		if _, err := w.Write(tmp[:]); err != nil {
			return err
		}
	}
	return w.Flush()
}

func readSegBloom(path string) (*segBloom, error) {
	data, err := os.ReadFile(path)
	if err != nil || len(data) < 8 {
		return nil, errors.New("short bloom.bin")
	}
	nb := binary.LittleEndian.Uint64(data[0:8])
	words := int(nb / 64)
	if len(data) < 8+words*8 {
		return nil, errors.New("truncated bloom.bin")
	}
	bits := make([]uint64, words)
	for i := 0; i < words; i++ {
		bits[i] = binary.LittleEndian.Uint64(data[8+i*8 : 16+i*8])
	}
	return &segBloom{bits: bits, numBits: nb}, nil
}

// ------------------------------------------------------------------ LiveBits

type SegLiveBits struct {
	mu        sync.RWMutex
	bits      []uint64
	liveCount atomic.Uint32
	numDocs   uint32
	path      string
}

func newSegLiveBits(numDocs uint32, path string) *SegLiveBits {
	words := (int(numDocs) + 63) / 64
	bits := make([]uint64, words)
	for i := range bits {
		bits[i] = ^uint64(0)
	}
	if rem := int(numDocs) % 64; rem != 0 && words > 0 {
		bits[words-1] = (uint64(1) << uint(rem)) - 1
	}
	lb := &SegLiveBits{bits: bits, numDocs: numDocs, path: path}
	lb.liveCount.Store(numDocs)
	return lb
}

func readSegLiveBits(numDocs uint32, path string) (*SegLiveBits, error) {
	data, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	words := (int(numDocs) + 63) / 64
	if len(data) < words*8 {
		return nil, errors.New("truncated live.bits")
	}
	bits := make([]uint64, words)
	var live uint32
	for i := 0; i < words; i++ {
		w := binary.LittleEndian.Uint64(data[i*8 : i*8+8])
		bits[i] = w
		// popcount
		x := w
		for x != 0 {
			x &= x - 1
			live++
		}
	}
	if live > numDocs {
		live = numDocs
	}
	lb := &SegLiveBits{bits: bits, numDocs: numDocs, path: path}
	lb.liveCount.Store(live)
	return lb, nil
}

func (lb *SegLiveBits) Persist() error {
	lb.mu.RLock()
	buf := make([]byte, len(lb.bits)*8)
	for i, w := range lb.bits {
		binary.LittleEndian.PutUint64(buf[i*8:i*8+8], w)
	}
	lb.mu.RUnlock()
	tmp := lb.path + ".tmp"
	if err := os.WriteFile(tmp, buf, 0o644); err != nil {
		return err
	}
	return os.Rename(tmp, lb.path)
}

func (lb *SegLiveBits) IsLive(docID uint32) bool {
	if docID >= lb.numDocs {
		return false
	}
	lb.mu.RLock()
	ok := lb.bits[docID/64]&(1<<(docID%64)) != 0
	lb.mu.RUnlock()
	return ok
}

func (lb *SegLiveBits) Snapshot() []uint64 {
	lb.mu.RLock()
	cp := make([]uint64, len(lb.bits))
	copy(cp, lb.bits)
	lb.mu.RUnlock()
	return cp
}

func (lb *SegLiveBits) Count() uint32 { return lb.liveCount.Load() }

func (lb *SegLiveBits) Kill(docID uint32) bool {
	if docID >= lb.numDocs {
		return false
	}
	lb.mu.Lock()
	defer lb.mu.Unlock()
	mask := uint64(1) << (docID % 64)
	if lb.bits[docID/64]&mask != 0 {
		lb.bits[docID/64] &^= mask
		lb.liveCount.Add(^uint32(0))
		return true
	}
	return false
}

func SegBitIsSet(bits []uint64, docID uint32) bool {
	idx := int(docID / 64)
	return idx < len(bits) && bits[idx]&(1<<(docID%64)) != 0
}

// ------------------------------------------------------------------ Streaming BlockStore (s2)

type blockDocEntry struct {
	blockIdx uint32
	off      uint32
	length   uint32
}

type blockStoreWriter struct {
	f            *os.File
	w            *bufio.Writer
	fileOff      uint64
	docEntries   []blockDocEntry
	blockOffsets []uint64
	curBuf       []byte
	compBuf      []byte
}

func createBlockStore(path string) (*blockStoreWriter, error) {
	f, err := os.Create(path)
	if err != nil {
		return nil, err
	}
	return &blockStoreWriter{
		f:            f,
		w:            bufio.NewWriterSize(f, 32*1024),
		blockOffsets: []uint64{0},
		curBuf:       make([]byte, 0, segBlockTargetBytes),
	}, nil
}

func (bw *blockStoreWriter) push(data []byte) error {
	if len(bw.curBuf) > 0 && len(bw.curBuf)+len(data) > segBlockTargetBytes {
		if err := bw.flushBlock(); err != nil {
			return err
		}
	}
	blkIdx := uint32(len(bw.blockOffsets) - 1)
	off := uint32(len(bw.curBuf))
	bw.curBuf = append(bw.curBuf, data...)
	bw.docEntries = append(bw.docEntries, blockDocEntry{blkIdx, off, uint32(len(data))})
	if len(bw.curBuf) >= segBlockTargetBytes {
		return bw.flushBlock()
	}
	return nil
}

func (bw *blockStoreWriter) flushBlock() error {
	if len(bw.curBuf) == 0 {
		return nil
	}
	bw.compBuf = s2.Encode(bw.compBuf[:cap(bw.compBuf)], bw.curBuf)
	if _, err := bw.w.Write(bw.compBuf); err != nil {
		return err
	}
	bw.fileOff += uint64(len(bw.compBuf))
	bw.blockOffsets = append(bw.blockOffsets, bw.fileOff)
	bw.curBuf = bw.curBuf[:0]
	return nil
}

func (bw *blockStoreWriter) finish() error {
	defer bw.f.Close()
	if err := bw.flushBlock(); err != nil {
		return err
	}
	numDocs := uint32(len(bw.docEntries))
	blockCount := uint32(len(bw.blockOffsets) - 1)
	entriesOff := bw.fileOff
	var b12 [12]byte
	for _, e := range bw.docEntries {
		binary.LittleEndian.PutUint32(b12[0:4], e.blockIdx)
		binary.LittleEndian.PutUint32(b12[4:8], e.off)
		binary.LittleEndian.PutUint32(b12[8:12], e.length)
		if _, err := bw.w.Write(b12[:]); err != nil {
			return err
		}
	}
	offsetsOff := entriesOff + uint64(numDocs)*12
	var b8 [8]byte
	for _, bo := range bw.blockOffsets {
		binary.LittleEndian.PutUint64(b8[:], bo)
		if _, err := bw.w.Write(b8[:]); err != nil {
			return err
		}
	}
	var ftr [24]byte
	binary.LittleEndian.PutUint64(ftr[0:8], entriesOff)
	binary.LittleEndian.PutUint64(ftr[8:16], offsetsOff)
	binary.LittleEndian.PutUint32(ftr[16:20], numDocs)
	binary.LittleEndian.PutUint32(ftr[20:24], blockCount)
	if _, err := bw.w.Write(ftr[:]); err != nil {
		return err
	}
	if err := bw.w.Flush(); err != nil {
		return err
	}
	return nil
}

type cachedBlock struct {
	idx  uint32
	data []byte
}

type blockStoreReader struct {
	f           *os.File
	numDocs     uint32
	blockCount  uint32
	entriesOff  uint64
	offsetsBase uint64
	mu          sync.Mutex
	cache       []cachedBlock
}

func openBlockStore(path string) (*blockStoreReader, error) {
	f, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	st, err := f.Stat()
	if err != nil || st.Size() < 24 {
		f.Close()
		return nil, errors.New("short block store")
	}
	var ftr [24]byte
	if _, err := f.ReadAt(ftr[:], st.Size()-24); err != nil {
		f.Close()
		return nil, err
	}
	return &blockStoreReader{
		f:           f,
		entriesOff:  binary.LittleEndian.Uint64(ftr[0:8]),
		offsetsBase: binary.LittleEndian.Uint64(ftr[8:16]),
		numDocs:     binary.LittleEndian.Uint32(ftr[16:20]),
		blockCount:  binary.LittleEndian.Uint32(ftr[20:24]),
		cache:       make([]cachedBlock, 0, segBlockCacheCap),
	}, nil
}

func (br *blockStoreReader) close() { _ = br.f.Close() }

func (br *blockStoreReader) readDoc(docID uint32) ([]byte, error) {
	if docID >= br.numDocs {
		return nil, errors.New("docID out of bounds")
	}
	var entry [12]byte
	if _, err := br.f.ReadAt(entry[:], int64(br.entriesOff+uint64(docID)*12)); err != nil {
		return nil, err
	}
	blkIdx := binary.LittleEndian.Uint32(entry[0:4])
	off := int(binary.LittleEndian.Uint32(entry[4:8]))
	length := int(binary.LittleEndian.Uint32(entry[8:12]))
	blk, err := br.readBlock(blkIdx)
	if err != nil {
		return nil, err
	}
	if off+length > len(blk) {
		return nil, errors.New("corrupt block entry")
	}
	out := make([]byte, length)
	copy(out, blk[off:off+length])
	return out, nil
}

func (br *blockStoreReader) readBlock(blkIdx uint32) ([]byte, error) {
	if blkIdx >= br.blockCount {
		return nil, errors.New("blockIdx out of bounds")
	}
	br.mu.Lock()
	for i := range br.cache {
		if br.cache[i].idx == blkIdx {
			cb := br.cache[i]
			copy(br.cache[i:], br.cache[i+1:])
			br.cache[len(br.cache)-1] = cb
			br.mu.Unlock()
			return cb.data, nil
		}
	}
	br.mu.Unlock()

	var offs [16]byte
	if _, err := br.f.ReadAt(offs[:], int64(br.offsetsBase+uint64(blkIdx)*8)); err != nil {
		return nil, err
	}
	start := binary.LittleEndian.Uint64(offs[0:8])
	end := binary.LittleEndian.Uint64(offs[8:16])
	comp := make([]byte, end-start)
	if _, err := br.f.ReadAt(comp, int64(start)); err != nil {
		return nil, err
	}
	raw, err := s2.Decode(nil, comp)
	if err != nil {
		return nil, err
	}

	br.mu.Lock()
	if len(br.cache) >= segBlockCacheCap {
		copy(br.cache, br.cache[1:])
		br.cache = br.cache[:len(br.cache)-1]
	}
	br.cache = append(br.cache, cachedBlock{idx: blkIdx, data: raw})
	br.mu.Unlock()
	return raw, nil
}

// ------------------------------------------------------------------ Segment Metadata

type SegIDBlock struct {
	First string `json:"f"`
	Off   uint64 `json:"o"`
	Len   uint32 `json:"l"`
}

type SegNumColMeta struct {
	Offset uint64 `json:"o"`
}

type SegKwColMeta struct {
	DictOffset    uint64 `json:"do"`
	DictLen       uint64 `json:"dl"`
	NumTerms      uint32 `json:"nt"`
	SingleValued  bool   `json:"sv"`
	OrdsOffset    uint64 `json:"oo"`
	OffsetsOffset uint64 `json:"fo"`
}

type SegInvFieldMeta struct {
	IsText     bool         `json:"t"`
	DocsWith   uint64       `json:"dw"`
	SumLen     uint64       `json:"sl"`
	LensOffset uint64       `json:"lo"`
	DictSparse []SegIDBlock `json:"ds"`
}

type SegHeader struct {
	ID                uint64                     `json:"id"`
	NumDocs           uint32                     `json:"n"`
	Tier              uint8                      `json:"tier"`
	IDBlocks          []SegIDBlock               `json:"ib"`
	MetaSeqOffset     uint64                     `json:"mso"`
	MetaVerOffset     uint64                     `json:"mvo"`
	MetaRoutingOffset uint64                     `json:"mro"`
	NumFields         map[string]SegNumColMeta   `json:"nf"`
	KwFields          map[string]SegKwColMeta    `json:"kf"`
	InvFields         map[string]SegInvFieldMeta `json:"if"`
}

// ------------------------------------------------------------------ Segment Build Input

type SegInvInput struct {
	IsText   bool
	Postings map[string][]TextTermPosting
	Lens     []uint32
	DocsWith uint64
	SumLen   uint64
}

type SegBuildInput struct {
	IDs       []string
	Sources   [][]byte
	SeqNos    []int64
	Versions  []struct{ Doc uint32; Ver int64 }
	Routing   []struct{ Doc uint32; R string }
	NumCols   map[string][]float64
	KwCols    map[string][][]string
	InvFields map[string]*SegInvInput
}

func WriteSegment(dir string, segID uint64, tier uint8, in *SegBuildInput) (*DiskSegment, error) {
	segDir := filepath.Join(dir, fmt.Sprintf("seg_%08d", segID))
	tmpDir := segDir + ".tmp"
	_ = os.RemoveAll(tmpDir)
	if err := os.MkdirAll(tmpDir, 0o755); err != nil {
		return nil, err
	}
	numDocs := uint32(len(in.IDs))

	// 1. docs.src
	sw, err := createBlockStore(filepath.Join(tmpDir, "docs.src"))
	if err != nil {
		return nil, err
	}
	for _, src := range in.Sources {
		if err := sw.push(src); err != nil {
			return nil, err
		}
	}
	if err := sw.finish(); err != nil {
		return nil, err
	}

	// 2. bloom.bin & ids.bin
	bloom := newSegBloom(len(in.IDs))
	type idPair struct {
		id  string
		doc uint32
	}
	sortedIDs := make([]idPair, len(in.IDs))
	for i, id := range in.IDs {
		bloom.insert([]byte(id))
		sortedIDs[i] = idPair{id, uint32(i)}
	}
	if err := bloom.writeTo(filepath.Join(tmpDir, "bloom.bin")); err != nil {
		return nil, err
	}
	sort.Slice(sortedIDs, func(i, j int) bool { return sortedIDs[i].id < sortedIDs[j].id })

	var idBlocks []SegIDBlock
	{
		f, err := os.Create(filepath.Join(tmpDir, "ids.bin"))
		if err != nil {
			return nil, err
		}
		w := bufio.NewWriter(f)
		var fileOff uint64
		blk := make([]byte, 0, 4096)
		for i := 0; i < len(sortedIDs); i += segIDBlockDocs {
			end := i + segIDBlockDocs
			if end > len(sortedIDs) {
				end = len(sortedIDs)
			}
			chunk := sortedIDs[i:end]
			blk = blk[:0]
			blk = binary.LittleEndian.AppendUint16(blk, uint16(len(chunk)))
			for _, p := range chunk {
				blk = binary.LittleEndian.AppendUint16(blk, uint16(len(p.id)))
				blk = append(blk, p.id...)
				blk = binary.LittleEndian.AppendUint32(blk, p.doc)
			}
			if _, err := w.Write(blk); err != nil {
				f.Close()
				return nil, err
			}
			idBlocks = append(idBlocks, SegIDBlock{First: chunk[0].id, Off: fileOff, Len: uint32(len(blk))})
			fileOff += uint64(len(blk))
		}
		if err := w.Flush(); err != nil {
			f.Close()
			return nil, err
		}
		f.Close()
	}

	// 3. meta.bin
	var metaSeqOff, metaVerOff, metaRoutingOff uint64
	{
		f, err := os.Create(filepath.Join(tmpDir, "meta.bin"))
		if err != nil {
			return nil, err
		}
		w := bufio.NewWriter(f)
		var b4 [4]byte
		var b8 [8]byte
		var strOff uint32
		binary.LittleEndian.PutUint32(b4[:], 0)
		_, _ = w.Write(b4[:])
		for _, id := range in.IDs {
			strOff += uint32(len(id))
			binary.LittleEndian.PutUint32(b4[:], strOff)
			_, _ = w.Write(b4[:])
		}
		for _, id := range in.IDs {
			_, _ = w.WriteString(id)
		}
		metaSeqOff = uint64(numDocs+1)*4 + uint64(strOff)
		for _, s := range in.SeqNos {
			binary.LittleEndian.PutUint64(b8[:], uint64(s))
			_, _ = w.Write(b8[:])
		}
		metaVerOff = metaSeqOff + uint64(numDocs)*8
		binary.LittleEndian.PutUint32(b4[:], uint32(len(in.Versions)))
		_, _ = w.Write(b4[:])
		for _, v := range in.Versions {
			binary.LittleEndian.PutUint32(b4[:], v.Doc)
			_, _ = w.Write(b4[:])
			binary.LittleEndian.PutUint64(b8[:], uint64(v.Ver))
			_, _ = w.Write(b8[:])
		}
		metaRoutingOff = metaVerOff + 4 + uint64(len(in.Versions))*12
		binary.LittleEndian.PutUint32(b4[:], uint32(len(in.Routing)))
		_, _ = w.Write(b4[:])
		for _, r := range in.Routing {
			binary.LittleEndian.PutUint32(b4[:], r.Doc)
			_, _ = w.Write(b4[:])
			binary.LittleEndian.PutUint32(b4[:], uint32(len(r.R)))
			_, _ = w.Write(b4[:])
			_, _ = w.WriteString(r.R)
		}
		if err := w.Flush(); err != nil {
			f.Close()
			return nil, err
		}
		f.Close()
	}

	// 4. live.bits
	live := newSegLiveBits(numDocs, filepath.Join(tmpDir, "live.bits"))
	if err := live.Persist(); err != nil {
		return nil, err
	}

	// 5. cols.bin
	numFields := make(map[string]SegNumColMeta, len(in.NumCols))
	kwFields := make(map[string]SegKwColMeta, len(in.KwCols))
	{
		f, err := os.Create(filepath.Join(tmpDir, "cols.bin"))
		if err != nil {
			return nil, err
		}
		w := bufio.NewWriterSize(f, 32*1024)
		var off uint64
		var b4 [4]byte
		var b8 [8]byte

		numKeys := make([]string, 0, len(in.NumCols))
		for k := range in.NumCols {
			numKeys = append(numKeys, k)
		}
		sort.Strings(numKeys)
		for _, k := range numKeys {
			vals := in.NumCols[k]
			numFields[k] = SegNumColMeta{Offset: off}
			for _, v := range vals {
				binary.LittleEndian.PutUint64(b8[:], math.Float64bits(v))
				_, _ = w.Write(b8[:])
			}
			off += uint64(len(vals)) * 8
		}

		kwKeys := make([]string, 0, len(in.KwCols))
		for k := range in.KwCols {
			kwKeys = append(kwKeys, k)
		}
		sort.Strings(kwKeys)
		for _, k := range kwKeys {
			docVals := in.KwCols[k]
			singleValued := true
			seen := make(map[string]struct{})
			uniq := make([]string, 0)
			for _, vals := range docVals {
				if len(vals) > 1 {
					singleValued = false
				}
				for _, s := range vals {
					if _, ok := seen[s]; !ok {
						seen[s] = struct{}{}
						uniq = append(uniq, s)
					}
				}
			}
			sort.Strings(uniq)
			termToOrd := make(map[string]uint32, len(uniq))
			for i, t := range uniq {
				termToOrd[t] = uint32(i)
			}
			dictOff := off
			var strOff uint32
			binary.LittleEndian.PutUint32(b4[:], 0)
			_, _ = w.Write(b4[:])
			for _, t := range uniq {
				strOff += uint32(len(t))
				binary.LittleEndian.PutUint32(b4[:], strOff)
				_, _ = w.Write(b4[:])
			}
			for _, t := range uniq {
				_, _ = w.WriteString(t)
			}
			dictLen := uint64(len(uniq)+1)*4 + uint64(strOff)
			off += dictLen

			if singleValued {
				ordsOff := off
				for _, vals := range docVals {
					ord := ^uint32(0)
					if len(vals) > 0 {
						if o, ok := termToOrd[vals[0]]; ok {
							ord = o
						}
					}
					binary.LittleEndian.PutUint32(b4[:], ord)
					_, _ = w.Write(b4[:])
				}
				off += uint64(len(docVals)) * 4
				kwFields[k] = SegKwColMeta{
					DictOffset: dictOff, DictLen: dictLen, NumTerms: uint32(len(uniq)),
					SingleValued: true, OrdsOffset: ordsOff,
				}
			} else {
				offsetsOff := off
				var cur uint32
				binary.LittleEndian.PutUint32(b4[:], 0)
				_, _ = w.Write(b4[:])
				for _, vals := range docVals {
					cur += uint32(len(vals))
					binary.LittleEndian.PutUint32(b4[:], cur)
					_, _ = w.Write(b4[:])
				}
				off += uint64(len(docVals)+1) * 4
				ordsOff := off
				for _, vals := range docVals {
					for _, s := range vals {
						binary.LittleEndian.PutUint32(b4[:], termToOrd[s])
						_, _ = w.Write(b4[:])
					}
				}
				off += uint64(cur) * 4
				kwFields[k] = SegKwColMeta{
					DictOffset: dictOff, DictLen: dictLen, NumTerms: uint32(len(uniq)),
					SingleValued: false, OrdsOffset: ordsOff, OffsetsOffset: offsetsOff,
				}
			}
		}
		if err := w.Flush(); err != nil {
			f.Close()
			return nil, err
		}
		f.Close()
	}

	// 6. inv.bin
	invFields := make(map[string]SegInvFieldMeta, len(in.InvFields))
	{
		f, err := os.Create(filepath.Join(tmpDir, "inv.bin"))
		if err != nil {
			return nil, err
		}
		w := bufio.NewWriterSize(f, 32*1024)
		var off uint64
		var b4 [4]byte
		fkeys := make([]string, 0, len(in.InvFields))
		for k := range in.InvFields {
			fkeys = append(fkeys, k)
		}
		sort.Strings(fkeys)
		pbuf := make([]byte, 0, 4096)
		dblk := make([]byte, 0, 4096)
		type termLoc struct {
			term    string
			df      uint32
			postOff uint64
			postLen uint32
		}
		for _, fk := range fkeys {
			fin := in.InvFields[fk]
			lensOff := off
			if fin.IsText {
				for i := 0; i < int(numDocs); i++ {
					var l uint32
					if i < len(fin.Lens) {
						l = fin.Lens[i]
					}
					binary.LittleEndian.PutUint32(b4[:], l)
					_, _ = w.Write(b4[:])
				}
				off += uint64(numDocs) * 4
			}
			terms := make([]string, 0, len(fin.Postings))
			for t := range fin.Postings {
				terms = append(terms, t)
			}
			sort.Strings(terms)
			var dictSparse []SegIDBlock
			pending := make([]termLoc, 0, segDictBlockTerms)
			flushDict := func() error {
				if len(pending) == 0 {
					return nil
				}
				dblk = dblk[:0]
				dblk = binary.LittleEndian.AppendUint16(dblk, uint16(len(pending)))
				for _, tl := range pending {
					dblk = binary.LittleEndian.AppendUint16(dblk, uint16(len(tl.term)))
					dblk = append(dblk, tl.term...)
					dblk = binary.LittleEndian.AppendUint32(dblk, tl.df)
					dblk = binary.LittleEndian.AppendUint64(dblk, tl.postOff)
					dblk = binary.LittleEndian.AppendUint32(dblk, tl.postLen)
				}
				blkOff := off
				if _, err := w.Write(dblk); err != nil {
					return err
				}
				off += uint64(len(dblk))
				dictSparse = append(dictSparse, SegIDBlock{First: pending[0].term, Off: blkOff, Len: uint32(len(dblk))})
				pending = pending[:0]
				return nil
			}
			for _, t := range terms {
				list := fin.Postings[t]
				if len(list) == 0 {
					continue
				}
				pbuf = pbuf[:0]
				var prevDoc uint32
				for _, p := range list {
					d := uint32(p.Ord)
					pbuf = appendUvarint32(pbuf, d-prevDoc)
					prevDoc = d
					if fin.IsText {
						pbuf = appendUvarint32(pbuf, p.TF)
					}
				}
				po := off
				if _, err := w.Write(pbuf); err != nil {
					f.Close()
					return nil, err
				}
				off += uint64(len(pbuf))
				pending = append(pending, termLoc{t, uint32(len(list)), po, uint32(len(pbuf))})
				if len(pending) >= segDictBlockTerms {
					if err := flushDict(); err != nil {
						f.Close()
						return nil, err
					}
				}
			}
			if err := flushDict(); err != nil {
				f.Close()
				return nil, err
			}
			invFields[fk] = SegInvFieldMeta{
				IsText: fin.IsText, DocsWith: fin.DocsWith, SumLen: fin.SumLen,
				LensOffset: lensOff, DictSparse: dictSparse,
			}
		}
		if err := w.Flush(); err != nil {
			f.Close()
			return nil, err
		}
		f.Close()
	}

	// 7. header.json
	hdr := SegHeader{
		ID: segID, NumDocs: numDocs, Tier: tier, IDBlocks: idBlocks,
		MetaSeqOffset: metaSeqOff, MetaVerOffset: metaVerOff, MetaRoutingOffset: metaRoutingOff,
		NumFields: numFields, KwFields: kwFields, InvFields: invFields,
	}
	hb, err := json.Marshal(&hdr)
	if err != nil {
		return nil, err
	}
	if err := os.WriteFile(filepath.Join(tmpDir, "header.json"), hb, 0o644); err != nil {
		return nil, err
	}
	if err := os.Rename(tmpDir, segDir); err != nil {
		return nil, err
	}
	return OpenDiskSegment(segDir)
}

// ------------------------------------------------------------------ DiskSegment Reader

type DiskSegment struct {
	Dir       string
	Header    SegHeader
	bloom     *segBloom
	Live      *SegLiveBits
	docsStore *blockStoreReader
	metaFile  *os.File
	idsFile   *os.File
	colsFile  *os.File
	invFile   *os.File
	versions  map[uint32]int64
	routing   map[uint32]string
}

func OpenDiskSegment(segDir string) (*DiskSegment, error) {
	hb, err := os.ReadFile(filepath.Join(segDir, "header.json"))
	if err != nil {
		return nil, err
	}
	var hdr SegHeader
	if err := json.Unmarshal(hb, &hdr); err != nil {
		return nil, err
	}
	bloom, err := readSegBloom(filepath.Join(segDir, "bloom.bin"))
	if err != nil {
		return nil, err
	}
	live, err := readSegLiveBits(hdr.NumDocs, filepath.Join(segDir, "live.bits"))
	if err != nil {
		return nil, err
	}
	ds, err := openBlockStore(filepath.Join(segDir, "docs.src"))
	if err != nil {
		return nil, err
	}
	metaFile, err := os.Open(filepath.Join(segDir, "meta.bin"))
	if err != nil {
		ds.close()
		return nil, err
	}
	idsFile, err := os.Open(filepath.Join(segDir, "ids.bin"))
	if err != nil {
		ds.close()
		metaFile.Close()
		return nil, err
	}
	colsFile, err := os.Open(filepath.Join(segDir, "cols.bin"))
	if err != nil {
		ds.close()
		metaFile.Close()
		idsFile.Close()
		return nil, err
	}
	invFile, err := os.Open(filepath.Join(segDir, "inv.bin"))
	if err != nil {
		ds.close()
		metaFile.Close()
		idsFile.Close()
		colsFile.Close()
		return nil, err
	}

	versions := map[uint32]int64{}
	var b4 [4]byte
	if _, err := metaFile.ReadAt(b4[:], int64(hdr.MetaVerOffset)); err == nil {
		cnt := int(binary.LittleEndian.Uint32(b4[:]))
		if cnt > 0 {
			buf := make([]byte, cnt*12)
			if _, err := metaFile.ReadAt(buf, int64(hdr.MetaVerOffset+4)); err == nil {
				for i := 0; i < cnt; i++ {
					d := binary.LittleEndian.Uint32(buf[i*12 : i*12+4])
					v := int64(binary.LittleEndian.Uint64(buf[i*12+4 : i*12+12]))
					versions[d] = v
				}
			}
		}
	}
	routing := map[uint32]string{}
	if _, err := metaFile.ReadAt(b4[:], int64(hdr.MetaRoutingOffset)); err == nil {
		cnt := int(binary.LittleEndian.Uint32(b4[:]))
		off := int64(hdr.MetaRoutingOffset + 4)
		var b8 [8]byte
		for i := 0; i < cnt; i++ {
			if _, err := metaFile.ReadAt(b8[:], off); err != nil {
				break
			}
			d := binary.LittleEndian.Uint32(b8[0:4])
			l := int(binary.LittleEndian.Uint32(b8[4:8]))
			off += 8
			sb := make([]byte, l)
			if _, err := metaFile.ReadAt(sb, off); err != nil {
				break
			}
			off += int64(l)
			routing[d] = string(sb)
		}
	}

	return &DiskSegment{
		Dir: segDir, Header: hdr, bloom: bloom, Live: live,
		docsStore: ds, metaFile: metaFile, idsFile: idsFile,
		colsFile: colsFile, invFile: invFile,
		versions: versions, routing: routing,
	}, nil
}

func (s *DiskSegment) Close() {
	s.docsStore.close()
	_ = s.metaFile.Close()
	_ = s.idsFile.Close()
	_ = s.colsFile.Close()
	_ = s.invFile.Close()
}

func (s *DiskSegment) FindLiveID(id string) (uint32, bool) {
	if !s.bloom.mayContain([]byte(id)) || len(s.Header.IDBlocks) == 0 {
		return 0, false
	}
	idx := sort.Search(len(s.Header.IDBlocks), func(i int) bool {
		return s.Header.IDBlocks[i].First > id
	}) - 1
	if idx < 0 {
		return 0, false
	}
	blk := s.Header.IDBlocks[idx]
	buf := make([]byte, blk.Len)
	if _, err := s.idsFile.ReadAt(buf, int64(blk.Off)); err != nil || len(buf) < 2 {
		return 0, false
	}
	cnt := int(binary.LittleEndian.Uint16(buf[0:2]))
	pos := 2
	target := []byte(id)
	for i := 0; i < cnt && pos+2 <= len(buf); i++ {
		slen := int(binary.LittleEndian.Uint16(buf[pos : pos+2]))
		pos += 2
		if pos+slen+4 > len(buf) {
			break
		}
		cur := buf[pos : pos+slen]
		pos += slen
		docID := binary.LittleEndian.Uint32(buf[pos : pos+4])
		pos += 4
		cmp := bytes.Compare(cur, target)
		if cmp == 0 {
			if s.Live.IsLive(docID) {
				return docID, true
			}
			return 0, false
		}
		if cmp > 0 {
			return 0, false
		}
	}
	return 0, false
}

func (s *DiskSegment) ReadID(docID uint32) (string, error) {
	var offs [8]byte
	if _, err := s.metaFile.ReadAt(offs[:], int64(docID)*4); err != nil {
		return "", err
	}
	start := int64(binary.LittleEndian.Uint32(offs[0:4]))
	end := int64(binary.LittleEndian.Uint32(offs[4:8]))
	base := int64(s.Header.NumDocs+1) * 4
	buf := make([]byte, end-start)
	if _, err := s.metaFile.ReadAt(buf, base+start); err != nil {
		return "", err
	}
	return string(buf), nil
}

func (s *DiskSegment) ReadSeqNo(docID uint32) int64 {
	var b [8]byte
	if _, err := s.metaFile.ReadAt(b[:], int64(s.Header.MetaSeqOffset)+int64(docID)*8); err != nil {
		return 0
	}
	return int64(binary.LittleEndian.Uint64(b[:]))
}

func (s *DiskSegment) Version(docID uint32) int64 {
	if v, ok := s.versions[docID]; ok {
		return v
	}
	return 1
}

func (s *DiskSegment) Routing(docID uint32) string { return s.routing[docID] }

func (s *DiskSegment) ReadSourceBytes(docID uint32) ([]byte, error) {
	return s.docsStore.readDoc(docID)
}

func (s *DiskSegment) ReadNumChunk(field string, start uint32, count int, rawBuf *[]byte, out *[]float64) bool {
	meta, ok := s.Header.NumFields[field]
	if !ok {
		return false
	}
	need := count * 8
	if cap(*rawBuf) < need {
		*rawBuf = make([]byte, need)
	}
	buf := (*rawBuf)[:need]
	if _, err := s.colsFile.ReadAt(buf, int64(meta.Offset)+int64(start)*8); err != nil {
		return false
	}
	if cap(*out) < count {
		*out = make([]float64, count)
	}
	vals := (*out)[:count]
	for i := 0; i < count; i++ {
		vals[i] = math.Float64frombits(binary.LittleEndian.Uint64(buf[i*8 : i*8+8]))
	}
	*out = vals
	return true
}

func (s *DiskSegment) ReadKwDict(field string) ([]string, bool) {
	meta, ok := s.Header.KwFields[field]
	if !ok {
		return nil, false
	}
	buf := make([]byte, meta.DictLen)
	if _, err := s.colsFile.ReadAt(buf, int64(meta.DictOffset)); err != nil {
		return nil, false
	}
	n := int(meta.NumTerms)
	base := (n + 1) * 4
	out := make([]string, n)
	for i := 0; i < n; i++ {
		st := int(binary.LittleEndian.Uint32(buf[i*4 : i*4+4]))
		en := int(binary.LittleEndian.Uint32(buf[(i+1)*4 : (i+1)*4+4]))
		out[i] = string(buf[base+st : base+en])
	}
	return out, true
}

func (s *DiskSegment) AggKwTerms(field string, matchingDocs []uint32, outCounts map[string]uint64) bool {
	meta, ok := s.Header.KwFields[field]
	if !ok {
		return false
	}
	if len(matchingDocs) == 0 {
		return true
	}
	counts := make([]uint64, meta.NumTerms)
	const chunkDocs = uint32(8192)
	if meta.SingleValued {
		var buf []byte
		for i := 0; i < len(matchingDocs); {
			ws := (matchingDocs[i] / chunkDocs) * chunkDocs
			we := ws + chunkDocs
			if we > s.Header.NumDocs {
				we = s.Header.NumDocs
			}
			need := int(we-ws) * 4
			if cap(buf) < need {
				buf = make([]byte, need)
			}
			buf = buf[:need]
			if _, err := s.colsFile.ReadAt(buf, int64(meta.OrdsOffset)+int64(ws)*4); err != nil {
				return false
			}
			for i < len(matchingDocs) && matchingDocs[i] < we {
				off := int(matchingDocs[i]-ws) * 4
				ord := binary.LittleEndian.Uint32(buf[off : off+4])
				if int(ord) < len(counts) {
					counts[ord]++
				}
				i++
			}
		}
	} else {
		var offBuf, ordBuf []byte
		for i := 0; i < len(matchingDocs); {
			ws := (matchingDocs[i] / chunkDocs) * chunkDocs
			we := ws + chunkDocs
			if we > s.Header.NumDocs {
				we = s.Header.NumDocs
			}
			cnt := int(we - ws)
			needOff := (cnt + 1) * 4
			if cap(offBuf) < needOff {
				offBuf = make([]byte, needOff)
			}
			offBuf = offBuf[:needOff]
			if _, err := s.colsFile.ReadAt(offBuf, int64(meta.OffsetsOffset)+int64(ws)*4); err != nil {
				return false
			}
			firstOrd := uint64(binary.LittleEndian.Uint32(offBuf[0:4]))
			lastOrd := uint64(binary.LittleEndian.Uint32(offBuf[cnt*4 : (cnt+1)*4]))
			if lastOrd > firstOrd {
				needOrd := int(lastOrd-firstOrd) * 4
				if cap(ordBuf) < needOrd {
					ordBuf = make([]byte, needOrd)
				}
				ordBuf = ordBuf[:needOrd]
				if _, err := s.colsFile.ReadAt(ordBuf, int64(meta.OrdsOffset)+int64(firstOrd)*4); err != nil {
					return false
				}
				for i < len(matchingDocs) && matchingDocs[i] < we {
					rel := int(matchingDocs[i] - ws)
					st := int(uint64(binary.LittleEndian.Uint32(offBuf[rel*4:rel*4+4])) - firstOrd)
					en := int(uint64(binary.LittleEndian.Uint32(offBuf[(rel+1)*4:(rel+1)*4+4])) - firstOrd)
					for k := st; k < en; k++ {
						ord := binary.LittleEndian.Uint32(ordBuf[k*4 : k*4+4])
						if int(ord) < len(counts) {
							counts[ord]++
						}
					}
					i++
				}
			} else {
				for i < len(matchingDocs) && matchingDocs[i] < we {
					i++
				}
			}
		}
	}
	dict, ok := s.ReadKwDict(field)
	if !ok {
		return false
	}
	for ord, cnt := range counts {
		if cnt > 0 {
			outCounts[dict[ord]] += cnt
		}
	}
	return true
}

func (s *DiskSegment) LookupTerm(field, term string) (df uint32, postOff uint64, postLen uint32, ok bool) {
	meta, has := s.Header.InvFields[field]
	if !has || len(meta.DictSparse) == 0 {
		return 0, 0, 0, false
	}
	idx := sort.Search(len(meta.DictSparse), func(i int) bool {
		return meta.DictSparse[i].First > term
	}) - 1
	if idx < 0 {
		return 0, 0, 0, false
	}
	blk := meta.DictSparse[idx]
	buf := make([]byte, blk.Len)
	if _, err := s.invFile.ReadAt(buf, int64(blk.Off)); err != nil || len(buf) < 2 {
		return 0, 0, 0, false
	}
	cnt := int(binary.LittleEndian.Uint16(buf[0:2]))
	pos := 2
	target := []byte(term)
	for i := 0; i < cnt; i++ {
		tlen := int(binary.LittleEndian.Uint16(buf[pos : pos+2]))
		pos += 2
		tb := buf[pos : pos+tlen]
		pos += tlen
		tdf := binary.LittleEndian.Uint32(buf[pos : pos+4])
		pos += 4
		tpo := binary.LittleEndian.Uint64(buf[pos : pos+8])
		pos += 8
		tpl := binary.LittleEndian.Uint32(buf[pos : pos+4])
		pos += 4
		cmp := bytes.Compare(tb, target)
		if cmp == 0 {
			return tdf, tpo, tpl, true
		}
		if cmp > 0 {
			return 0, 0, 0, false
		}
	}
	return 0, 0, 0, false
}

func (s *DiskSegment) ReadPostings(field, term string) []TextTermPosting {
	meta, has := s.Header.InvFields[field]
	if !has {
		return nil
	}
	df, po, pl, ok := s.LookupTerm(field, term)
	if !ok {
		return nil
	}
	raw := make([]byte, pl)
	if _, err := s.invFile.ReadAt(raw, int64(po)); err != nil {
		return nil
	}
	liveBits := s.Live.Snapshot()
	out := make([]TextTermPosting, 0, df)
	pos := 0
	var doc uint32
	for pos < len(raw) {
		delta, ok := readUvarint32(raw, &pos)
		if !ok {
			break
		}
		doc += delta
		tf := uint32(1)
		if meta.IsText {
			v, ok := readUvarint32(raw, &pos)
			if !ok {
				break
			}
			tf = v
		}
		if SegBitIsSet(liveBits, doc) {
			out = append(out, TextTermPosting{Ord: int32(doc), TF: tf})
		}
	}
	return out
}

func (s *DiskSegment) ReadDocLen(field string, docID uint32) uint32 {
	meta, has := s.Header.InvFields[field]
	if !has || !meta.IsText {
		return 0
	}
	var b [4]byte
	if _, err := s.invFile.ReadAt(b[:], int64(meta.LensOffset)+int64(docID)*4); err != nil {
		return 0
	}
	return binary.LittleEndian.Uint32(b[:])
}

// ------------------------------------------------------------------ Streaming K-Way Merge

type dictTermItem struct {
	term    string
	postOff uint64
	postLen uint32
}

type dictBlockIter struct {
	invFile *os.File
	blocks  []SegIDBlock
	blkIdx  int
	cur     []dictTermItem
	curPos  int
}

func (s *DiskSegment) streamFieldTerms(field string) *dictBlockIter {
	meta, ok := s.Header.InvFields[field]
	if !ok {
		return &dictBlockIter{}
	}
	return &dictBlockIter{invFile: s.invFile, blocks: meta.DictSparse}
}

func (it *dictBlockIter) next() (dictTermItem, bool) {
	for it.curPos >= len(it.cur) {
		if it.blkIdx >= len(it.blocks) {
			return dictTermItem{}, false
		}
		blk := it.blocks[it.blkIdx]
		it.blkIdx++
		buf := make([]byte, blk.Len)
		if _, err := it.invFile.ReadAt(buf, int64(blk.Off)); err != nil || len(buf) < 2 {
			continue
		}
		cnt := int(binary.LittleEndian.Uint16(buf[0:2]))
		it.cur = it.cur[:0]
		pos := 2
		for i := 0; i < cnt; i++ {
			tlen := int(binary.LittleEndian.Uint16(buf[pos : pos+2]))
			pos += 2
			term := string(buf[pos : pos+tlen])
			pos += tlen + 4 // skip df
			po := binary.LittleEndian.Uint64(buf[pos : pos+8])
			pos += 8
			pl := binary.LittleEndian.Uint32(buf[pos : pos+4])
			pos += 4
			it.cur = append(it.cur, dictTermItem{term, po, pl})
		}
		it.curPos = 0
	}
	res := it.cur[it.curPos]
	it.curPos++
	return res, true
}

type mergeHeapItem struct {
	term    string
	segIdx  int
	postOff uint64
	postLen uint32
}

type mergeHeap []mergeHeapItem

func (h mergeHeap) Len() int { return len(h) }
func (h mergeHeap) Less(i, j int) bool {
	if h[i].term != h[j].term {
		return h[i].term < h[j].term
	}
	return h[i].segIdx < h[j].segIdx
}
func (h mergeHeap) Swap(i, j int) { h[i], h[j] = h[j], h[i] }
func (h *mergeHeap) Push(x any)   { *h = append(*h, x.(mergeHeapItem)) }
func (h *mergeHeap) Pop() any {
	old := *h
	n := len(old)
	x := old[n-1]
	*h = old[:n-1]
	return x
}

func MergeSegments(dir string, newSegID uint64, newTier uint8, sources []*DiskSegment) (*DiskSegment, error) {
	segDir := filepath.Join(dir, fmt.Sprintf("seg_%08d", newSegID))
	tmpDir := segDir + ".tmp"
	_ = os.RemoveAll(tmpDir)
	if err := os.MkdirAll(tmpDir, 0o755); err != nil {
		return nil, err
	}

	liveSnaps := make([][]uint64, len(sources))
	docMaps := make([][]uint32, len(sources))
	var totalLive uint32
	for si, seg := range sources {
		bits := seg.Live.Snapshot()
		dm := make([]uint32, seg.Header.NumDocs)
		for d := uint32(0); d < seg.Header.NumDocs; d++ {
			if SegBitIsSet(bits, d) {
				dm[d] = totalLive
				totalLive++
			} else {
				dm[d] = ^uint32(0)
			}
		}
		liveSnaps[si] = bits
		docMaps[si] = dm
	}

	// 1. Stream docs.src
	sw, err := createBlockStore(filepath.Join(tmpDir, "docs.src"))
	if err != nil {
		return nil, err
	}
	for si, seg := range sources {
		bits := liveSnaps[si]
		for d := uint32(0); d < seg.Header.NumDocs; d++ {
			if !SegBitIsSet(bits, d) {
				continue
			}
			b, err := seg.ReadSourceBytes(d)
			if err != nil {
				return nil, err
			}
			if err := sw.push(b); err != nil {
				return nil, err
			}
		}
	}
	if err := sw.finish(); err != nil {
		return nil, err
	}

	// 2. meta.bin, bloom.bin, ids.bin
	bloom := newSegBloom(int(totalLive))
	type idPair struct {
		id  string
		doc uint32
	}
	sortedIDs := make([]idPair, 0, totalLive)
	var metaSeqOff, metaVerOff, metaRoutingOff uint64
	{
		idOffsets := make([]uint32, 0, totalLive+1)
		idOffsets = append(idOffsets, 0)
		var allIDLen uint32
		seqNos := make([]int64, 0, totalLive)
		var versions []struct{ doc uint32; ver int64 }
		var routing []struct{ doc uint32; r string }

		for si, seg := range sources {
			bits := liveSnaps[si]
			for d := uint32(0); d < seg.Header.NumDocs; d++ {
				if !SegBitIsSet(bits, d) {
					continue
				}
				nd := docMaps[si][d]
				id, err := seg.ReadID(d)
				if err != nil {
					return nil, err
				}
				bloom.insert([]byte(id))
				allIDLen += uint32(len(id))
				idOffsets = append(idOffsets, allIDLen)
				sortedIDs = append(sortedIDs, idPair{id, nd})
				seqNos = append(seqNos, seg.ReadSeqNo(d))
				if v := seg.Version(d); v != 1 {
					versions = append(versions, struct{ doc uint32; ver int64 }{nd, v})
				}
				if r := seg.Routing(d); r != "" {
					routing = append(routing, struct{ doc uint32; r string }{nd, r})
				}
			}
		}

		f, err := os.Create(filepath.Join(tmpDir, "meta.bin"))
		if err != nil {
			return nil, err
		}
		w := bufio.NewWriter(f)
		var b4 [4]byte
		var b8 [8]byte
		for _, o := range idOffsets {
			binary.LittleEndian.PutUint32(b4[:], o)
			_, _ = w.Write(b4[:])
		}
		for _, p := range sortedIDs {
			_, _ = w.WriteString(p.id)
		}
		metaSeqOff = uint64(totalLive+1)*4 + uint64(allIDLen)
		for _, s := range seqNos {
			binary.LittleEndian.PutUint64(b8[:], uint64(s))
			_, _ = w.Write(b8[:])
		}
		metaVerOff = metaSeqOff + uint64(totalLive)*8
		binary.LittleEndian.PutUint32(b4[:], uint32(len(versions)))
		_, _ = w.Write(b4[:])
		for _, v := range versions {
			binary.LittleEndian.PutUint32(b4[:], v.doc)
			_, _ = w.Write(b4[:])
			binary.LittleEndian.PutUint64(b8[:], uint64(v.ver))
			_, _ = w.Write(b8[:])
		}
		metaRoutingOff = metaVerOff + 4 + uint64(len(versions))*12
		binary.LittleEndian.PutUint32(b4[:], uint32(len(routing)))
		_, _ = w.Write(b4[:])
		for _, r := range routing {
			binary.LittleEndian.PutUint32(b4[:], r.doc)
			_, _ = w.Write(b4[:])
			binary.LittleEndian.PutUint32(b4[:], uint32(len(r.r)))
			_, _ = w.Write(b4[:])
			_, _ = w.WriteString(r.r)
		}
		if err := w.Flush(); err != nil {
			f.Close()
			return nil, err
		}
		f.Close()
	}

	if err := bloom.writeTo(filepath.Join(tmpDir, "bloom.bin")); err != nil {
		return nil, err
	}
	sort.Slice(sortedIDs, func(i, j int) bool { return sortedIDs[i].id < sortedIDs[j].id })
	var idBlocks []SegIDBlock
	{
		f, err := os.Create(filepath.Join(tmpDir, "ids.bin"))
		if err != nil {
			return nil, err
		}
		w := bufio.NewWriter(f)
		var fileOff uint64
		blk := make([]byte, 0, 4096)
		for i := 0; i < len(sortedIDs); i += segIDBlockDocs {
			end := i + segIDBlockDocs
			if end > len(sortedIDs) {
				end = len(sortedIDs)
			}
			chunk := sortedIDs[i:end]
			blk = blk[:0]
			blk = binary.LittleEndian.AppendUint16(blk, uint16(len(chunk)))
			for _, p := range chunk {
				blk = binary.LittleEndian.AppendUint16(blk, uint16(len(p.id)))
				blk = append(blk, p.id...)
				blk = binary.LittleEndian.AppendUint32(blk, p.doc)
			}
			if _, err := w.Write(blk); err != nil {
				f.Close()
				return nil, err
			}
			idBlocks = append(idBlocks, SegIDBlock{First: chunk[0].id, Off: fileOff, Len: uint32(len(blk))})
			fileOff += uint64(len(blk))
		}
		_ = w.Flush()
		f.Close()
	}
	sortedIDs = nil

	live := newSegLiveBits(totalLive, filepath.Join(tmpDir, "live.bits"))
	if err := live.Persist(); err != nil {
		return nil, err
	}

	// 3. Stream cols.bin
	numFieldSet := map[string]struct{}{}
	kwFieldSet := map[string]struct{}{}
	for _, seg := range sources {
		for k := range seg.Header.NumFields {
			numFieldSet[k] = struct{}{}
		}
		for k := range seg.Header.KwFields {
			kwFieldSet[k] = struct{}{}
		}
	}
	numKeys := make([]string, 0, len(numFieldSet))
	for k := range numFieldSet {
		numKeys = append(numKeys, k)
	}
	sort.Strings(numKeys)
	kwKeys := make([]string, 0, len(kwFieldSet))
	for k := range kwFieldSet {
		kwKeys = append(kwKeys, k)
	}
	sort.Strings(kwKeys)

	numFields := make(map[string]SegNumColMeta, len(numKeys))
	kwFields := make(map[string]SegKwColMeta, len(kwKeys))
	{
		f, err := os.Create(filepath.Join(tmpDir, "cols.bin"))
		if err != nil {
			return nil, err
		}
		w := bufio.NewWriterSize(f, 32*1024)
		var off uint64
		var b4 [4]byte
		var b8 [8]byte
		nanBits := math.Float64bits(math.NaN())
		var rawBuf []byte
		var fBuf []float64

		for _, field := range numKeys {
			numFields[field] = SegNumColMeta{Offset: off}
			for si, seg := range sources {
				bits := liveSnaps[si]
				n := int(seg.Header.NumDocs)
				if _, ok := seg.Header.NumFields[field]; ok {
					for st := 0; st < n; st += 8192 {
						cnt := n - st
						if cnt > 8192 {
							cnt = 8192
						}
						seg.ReadNumChunk(field, uint32(st), cnt, &rawBuf, &fBuf)
						for j, v := range fBuf {
							if SegBitIsSet(bits, uint32(st+j)) {
								binary.LittleEndian.PutUint64(b8[:], math.Float64bits(v))
								_, _ = w.Write(b8[:])
							}
						}
					}
				} else {
					for d := uint32(0); d < seg.Header.NumDocs; d++ {
						if SegBitIsSet(bits, d) {
							binary.LittleEndian.PutUint64(b8[:], nanBits)
							_, _ = w.Write(b8[:])
						}
					}
				}
			}
			off += uint64(totalLive) * 8
		}

		for _, field := range kwKeys {
			singleValued := true
			termSet := map[string]struct{}{}
			segDicts := make([][]string, len(sources))
			for si, seg := range sources {
				if meta, ok := seg.Header.KwFields[field]; ok {
					if !meta.SingleValued {
						singleValued = false
					}
					d, _ := seg.ReadKwDict(field)
					segDicts[si] = d
					for _, t := range d {
						termSet[t] = struct{}{}
					}
				}
			}
			uniq := make([]string, 0, len(termSet))
			for t := range termSet {
				uniq = append(uniq, t)
			}
			sort.Strings(uniq)
			termToOrd := make(map[string]uint32, len(uniq))
			for i, t := range uniq {
				termToOrd[t] = uint32(i)
			}
			remaps := make([][]uint32, len(sources))
			for si, d := range segDicts {
				rm := make([]uint32, len(d))
				for i, t := range d {
					rm[i] = termToOrd[t]
				}
				remaps[si] = rm
			}
			dictOff := off
			var strOff uint32
			binary.LittleEndian.PutUint32(b4[:], 0)
			_, _ = w.Write(b4[:])
			for _, t := range uniq {
				strOff += uint32(len(t))
				binary.LittleEndian.PutUint32(b4[:], strOff)
				_, _ = w.Write(b4[:])
			}
			for _, t := range uniq {
				_, _ = w.WriteString(t)
			}
			dictLen := uint64(len(uniq)+1)*4 + uint64(strOff)
			off += dictLen

			if singleValued {
				ordsOff := off
				for si, seg := range sources {
					bits := liveSnaps[si]
					if meta, ok := seg.Header.KwFields[field]; ok {
						rm := remaps[si]
						for d := uint32(0); d < seg.Header.NumDocs; d++ {
							if !SegBitIsSet(bits, d) {
								continue
							}
							_, _ = seg.colsFile.ReadAt(b4[:], int64(meta.OrdsOffset)+int64(d)*4)
							oldOrd := binary.LittleEndian.Uint32(b4[:])
							newOrd := ^uint32(0)
							if oldOrd != ^uint32(0) {
								newOrd = rm[oldOrd]
							}
							binary.LittleEndian.PutUint32(b4[:], newOrd)
							_, _ = w.Write(b4[:])
						}
					} else {
						for d := uint32(0); d < seg.Header.NumDocs; d++ {
							if SegBitIsSet(bits, d) {
								binary.LittleEndian.PutUint32(b4[:], ^uint32(0))
								_, _ = w.Write(b4[:])
							}
						}
					}
				}
				off += uint64(totalLive) * 4
				kwFields[field] = SegKwColMeta{
					DictOffset: dictOff, DictLen: dictLen, NumTerms: uint32(len(uniq)),
					SingleValued: true, OrdsOffset: ordsOff,
				}
			} else {
				offsetsOff := off
				var cur uint32
				binary.LittleEndian.PutUint32(b4[:], 0)
				_, _ = w.Write(b4[:])
				var obuf [8]byte
				for si, seg := range sources {
					bits := liveSnaps[si]
					if meta, ok := seg.Header.KwFields[field]; ok {
						for d := uint32(0); d < seg.Header.NumDocs; d++ {
							if !SegBitIsSet(bits, d) {
								continue
							}
							if meta.SingleValued {
								_, _ = seg.colsFile.ReadAt(b4[:], int64(meta.OrdsOffset)+int64(d)*4)
								if binary.LittleEndian.Uint32(b4[:]) != ^uint32(0) {
									cur++
								}
							} else {
								_, _ = seg.colsFile.ReadAt(obuf[:], int64(meta.OffsetsOffset)+int64(d)*4)
								cur += binary.LittleEndian.Uint32(obuf[4:8]) - binary.LittleEndian.Uint32(obuf[0:4])
							}
							binary.LittleEndian.PutUint32(b4[:], cur)
							_, _ = w.Write(b4[:])
						}
					} else {
						for d := uint32(0); d < seg.Header.NumDocs; d++ {
							if SegBitIsSet(bits, d) {
								binary.LittleEndian.PutUint32(b4[:], cur)
								_, _ = w.Write(b4[:])
							}
						}
					}
				}
				off += uint64(totalLive+1) * 4
				ordsOff := off
				var tmpOrds []byte
				for si, seg := range sources {
					bits := liveSnaps[si]
					if meta, ok := seg.Header.KwFields[field]; ok {
						rm := remaps[si]
						for d := uint32(0); d < seg.Header.NumDocs; d++ {
							if !SegBitIsSet(bits, d) {
								continue
							}
							if meta.SingleValued {
								_, _ = seg.colsFile.ReadAt(b4[:], int64(meta.OrdsOffset)+int64(d)*4)
								oldOrd := binary.LittleEndian.Uint32(b4[:])
								if oldOrd != ^uint32(0) {
									binary.LittleEndian.PutUint32(b4[:], rm[oldOrd])
									_, _ = w.Write(b4[:])
								}
							} else {
								_, _ = seg.colsFile.ReadAt(obuf[:], int64(meta.OffsetsOffset)+int64(d)*4)
								st := uint64(binary.LittleEndian.Uint32(obuf[0:4]))
								en := uint64(binary.LittleEndian.Uint32(obuf[4:8]))
								if en > st {
									need := int(en-st) * 4
									if cap(tmpOrds) < need {
										tmpOrds = make([]byte, need)
									}
									tmpOrds = tmpOrds[:need]
									_, _ = seg.colsFile.ReadAt(tmpOrds, int64(meta.OrdsOffset)+int64(st)*4)
									for k := 0; k < int(en-st); k++ {
										oldOrd := binary.LittleEndian.Uint32(tmpOrds[k*4 : k*4+4])
										binary.LittleEndian.PutUint32(b4[:], rm[oldOrd])
										_, _ = w.Write(b4[:])
									}
								}
							}
						}
					}
				}
				off += uint64(cur) * 4
				kwFields[field] = SegKwColMeta{
					DictOffset: dictOff, DictLen: dictLen, NumTerms: uint32(len(uniq)),
					SingleValued: false, OrdsOffset: ordsOff, OffsetsOffset: offsetsOff,
				}
			}
		}
		_ = w.Flush()
		f.Close()
	}

	// 4. Stream inv.bin via k-way merge
	invFieldMap := map[string]bool{}
	for _, seg := range sources {
		for k, m := range seg.Header.InvFields {
			invFieldMap[k] = m.IsText
		}
	}
	invKeys := make([]string, 0, len(invFieldMap))
	for k := range invFieldMap {
		invKeys = append(invKeys, k)
	}
	sort.Strings(invKeys)

	invFields := make(map[string]SegInvFieldMeta, len(invKeys))
	{
		f, err := os.Create(filepath.Join(tmpDir, "inv.bin"))
		if err != nil {
			return nil, err
		}
		w := bufio.NewWriterSize(f, 32*1024)
		var off uint64
		var b4 [4]byte
		pbuf := make([]byte, 0, 4096)
		dblk := make([]byte, 0, 4096)
		var rawPost []byte

		type termLoc struct {
			term    string
			df      uint32
			postOff uint64
			postLen uint32
		}

		for _, field := range invKeys {
			isText := invFieldMap[field]
			lensOff := off
			var docsWith, sumLen uint64
			if isText {
				for si, seg := range sources {
					bits := liveSnaps[si]
					if _, ok := seg.Header.InvFields[field]; ok {
						for d := uint32(0); d < seg.Header.NumDocs; d++ {
							if !SegBitIsSet(bits, d) {
								continue
							}
							l := seg.ReadDocLen(field, d)
							if l > 0 {
								docsWith++
								sumLen += uint64(l)
							}
							binary.LittleEndian.PutUint32(b4[:], l)
							_, _ = w.Write(b4[:])
						}
					} else {
						for d := uint32(0); d < seg.Header.NumDocs; d++ {
							if SegBitIsSet(bits, d) {
								binary.LittleEndian.PutUint32(b4[:], 0)
								_, _ = w.Write(b4[:])
							}
						}
					}
				}
				off += uint64(totalLive) * 4
			}

			iters := make([]*dictBlockIter, len(sources))
			h := &mergeHeap{}
			heap.Init(h)
			for si, seg := range sources {
				iters[si] = seg.streamFieldTerms(field)
				if item, ok := iters[si].next(); ok {
					heap.Push(h, mergeHeapItem{item.term, si, item.postOff, item.postLen})
				}
			}

			var dictSparse []SegIDBlock
			pending := make([]termLoc, 0, segDictBlockTerms)
			flushDict := func() error {
				if len(pending) == 0 {
					return nil
				}
				dblk = dblk[:0]
				dblk = binary.LittleEndian.AppendUint16(dblk, uint16(len(pending)))
				for _, tl := range pending {
					dblk = binary.LittleEndian.AppendUint16(dblk, uint16(len(tl.term)))
					dblk = append(dblk, tl.term...)
					dblk = binary.LittleEndian.AppendUint32(dblk, tl.df)
					dblk = binary.LittleEndian.AppendUint64(dblk, tl.postOff)
					dblk = binary.LittleEndian.AppendUint32(dblk, tl.postLen)
				}
				blkOff := off
				if _, err := w.Write(dblk); err != nil {
					return err
				}
				off += uint64(len(dblk))
				dictSparse = append(dictSparse, SegIDBlock{First: pending[0].term, Off: blkOff, Len: uint32(len(dblk))})
				pending = pending[:0]
				return nil
			}

			for h.Len() > 0 {
				first := heap.Pop(h).(mergeHeapItem)
				curTerm := first.term
				contribs := []mergeHeapItem{first}
				if item, ok := iters[first.segIdx].next(); ok {
					heap.Push(h, mergeHeapItem{item.term, first.segIdx, item.postOff, item.postLen})
				}
				for h.Len() > 0 && (*h)[0].term == curTerm {
					nxt := heap.Pop(h).(mergeHeapItem)
					contribs = append(contribs, nxt)
					if item, ok := iters[nxt.segIdx].next(); ok {
						heap.Push(h, mergeHeapItem{item.term, nxt.segIdx, item.postOff, item.postLen})
					}
				}
				sort.Slice(contribs, func(i, j int) bool { return contribs[i].segIdx < contribs[j].segIdx })
				pbuf = pbuf[:0]
				var prevDoc, df uint32
				for _, c := range contribs {
					if cap(rawPost) < int(c.postLen) {
						rawPost = make([]byte, c.postLen)
					}
					rawPost = rawPost[:c.postLen]
					if _, err := sources[c.segIdx].invFile.ReadAt(rawPost, int64(c.postOff)); err != nil {
						continue
					}
					dm := docMaps[c.segIdx]
					pos := 0
					var oldDoc uint32
					for pos < len(rawPost) {
						delta, ok := readUvarint32(rawPost, &pos)
						if !ok {
							break
						}
						oldDoc += delta
						tf := uint32(1)
						if isText {
							v, ok := readUvarint32(rawPost, &pos)
							if !ok {
								break
							}
							tf = v
						}
						if nd := dm[oldDoc]; nd != ^uint32(0) {
							pbuf = appendUvarint32(pbuf, nd-prevDoc)
							prevDoc = nd
							if isText {
								pbuf = appendUvarint32(pbuf, tf)
							}
							df++
						}
					}
				}
				if df > 0 {
					po := off
					_, _ = w.Write(pbuf)
					off += uint64(len(pbuf))
					pending = append(pending, termLoc{curTerm, df, po, uint32(len(pbuf))})
					if len(pending) >= segDictBlockTerms {
						_ = flushDict()
					}
				}
			}
			_ = flushDict()
			invFields[field] = SegInvFieldMeta{
				IsText: isText, DocsWith: docsWith, SumLen: sumLen,
				LensOffset: lensOff, DictSparse: dictSparse,
			}
		}
		_ = w.Flush()
		f.Close()
	}

	hdr := SegHeader{
		ID: newSegID, NumDocs: totalLive, Tier: newTier, IDBlocks: idBlocks,
		MetaSeqOffset: metaSeqOff, MetaVerOffset: metaVerOff, MetaRoutingOffset: metaRoutingOff,
		NumFields: numFields, KwFields: kwFields, InvFields: invFields,
	}
	hb, err := json.Marshal(&hdr)
	if err != nil {
		return nil, err
	}
	if err := os.WriteFile(filepath.Join(tmpDir, "header.json"), hb, 0o644); err != nil {
		return nil, err
	}
	if err := os.Rename(tmpDir, segDir); err != nil {
		return nil, err
	}
	return OpenDiskSegment(segDir)
}

// ------------------------------------------------------------------ SegmentSet & Manifest

type segManifest struct {
	NextSegID uint64   `json:"next_seg_id"`
	Segments  []uint64 `json:"segments"`
}

type SegmentSet struct {
	Dir        string
	NextSegID  uint64
	Segments   []*DiskSegment
	VisibleLen int
}

func OpenSegmentSet(dir string) (*SegmentSet, error) {
	// Clean up any orphaned temporary segment directories from interrupted writes/merges.
	if entries, err := os.ReadDir(dir); err == nil {
		for _, e := range entries {
			if e.IsDir() && strings.HasPrefix(e.Name(), "seg_") && strings.HasSuffix(e.Name(), ".tmp") {
				_ = os.RemoveAll(filepath.Join(dir, e.Name()))
			}
		}
	}
	mp := filepath.Join(dir, "manifest.json")
	data, err := os.ReadFile(mp)
	if err != nil {
		if os.IsNotExist(err) {
			return &SegmentSet{Dir: dir, NextSegID: 1}, nil
		}
		return nil, err
	}
	var m segManifest
	if err := json.Unmarshal(data, &m); err != nil {
		return nil, err
	}
	segs := make([]*DiskSegment, 0, len(m.Segments))
	for _, id := range m.Segments {
		sdir := filepath.Join(dir, fmt.Sprintf("seg_%08d", id))
		if _, err := os.Stat(sdir); err == nil {
			seg, err := OpenDiskSegment(sdir)
			if err != nil {
				for _, prev := range segs {
					prev.Close()
				}
				return nil, err
			}
			segs = append(segs, seg)
		}
	}
	nextID := m.NextSegID
	if nextID < 1 {
		nextID = 1
	}
	return &SegmentSet{Dir: dir, NextSegID: nextID, Segments: segs, VisibleLen: len(segs)}, nil
}

func (ss *SegmentSet) IsEmpty() bool { return ss == nil || len(ss.Segments) == 0 }

func (ss *SegmentSet) Len() int {
	if ss == nil {
		return 0
	}
	return len(ss.Segments)
}

func (ss *SegmentSet) DiskBytes() int64 {
	if ss == nil {
		return 0
	}
	var total int64
	for _, seg := range ss.Segments {
		if entries, err := os.ReadDir(seg.Dir); err == nil {
			for _, e := range entries {
				if info, err := e.Info(); err == nil {
					total += info.Size()
				}
			}
		}
	}
	return total
}

func (ss *SegmentSet) VisibleSegments() []*DiskSegment {
	if ss == nil {
		return nil
	}
	n := ss.VisibleLen
	if n > len(ss.Segments) {
		n = len(ss.Segments)
	}
	return ss.Segments[:n]
}

func (ss *SegmentSet) Refresh() {
	if ss != nil {
		ss.VisibleLen = len(ss.Segments)
	}
}

func (ss *SegmentSet) LiveCount() int {
	if ss == nil {
		return 0
	}
	total := 0
	for _, s := range ss.Segments {
		total += int(s.Live.Count())
	}
	return total
}

func (ss *SegmentSet) VisibleLiveCount() int {
	total := 0
	for _, s := range ss.VisibleSegments() {
		total += int(s.Live.Count())
	}
	return total
}

func (ss *SegmentSet) FindLive(id string) (*DiskSegment, uint32, bool) {
	if ss == nil {
		return nil, 0, false
	}
	for i := len(ss.Segments) - 1; i >= 0; i-- {
		if d, ok := ss.Segments[i].FindLiveID(id); ok {
			return ss.Segments[i], d, true
		}
	}
	return nil, 0, false
}

func (ss *SegmentSet) KillID(id string) bool {
	if ss == nil {
		return false
	}
	killed := false
	for i := len(ss.Segments) - 1; i >= 0; i-- {
		if d, ok := ss.Segments[i].FindLiveID(id); ok {
			if ss.Segments[i].Live.Kill(d) {
				_ = ss.Segments[i].Live.Persist()
				killed = true
			}
		}
	}
	return killed
}

// KillIDs marks all matching document IDs dead across segments and persists
// each dirty live.bits file at most once.
func (ss *SegmentSet) KillIDs(ids []string) int {
	if ss == nil || len(ids) == 0 || len(ss.Segments) == 0 {
		return 0
	}
	dirty := make([]bool, len(ss.Segments))
	total := 0
	for _, id := range ids {
		for i := len(ss.Segments) - 1; i >= 0; i-- {
			if d, ok := ss.Segments[i].FindLiveID(id); ok {
				if ss.Segments[i].Live.Kill(d) {
					dirty[i] = true
					total++
				}
			}
		}
	}
	for i, d := range dirty {
		if d {
			_ = ss.Segments[i].Live.Persist()
		}
	}
	return total
}

// DeleteFromDisk closes all open segment handles and removes the segment directory.
func (ss *SegmentSet) DeleteFromDisk() {
	if ss == nil {
		return
	}
	for _, seg := range ss.Segments {
		seg.Close()
	}
	ss.Segments = nil
	ss.VisibleLen = 0
	if ss.Dir != "" {
		_ = os.RemoveAll(ss.Dir)
	}
}

func (ss *SegmentSet) SaveManifest() error {
	if ss == nil || ss.Dir == "" {
		return nil
	}
	if err := os.MkdirAll(ss.Dir, 0o755); err != nil {
		return err
	}
	ids := make([]uint64, len(ss.Segments))
	for i, s := range ss.Segments {
		ids[i] = s.Header.ID
	}
	b, err := json.Marshal(segManifest{NextSegID: ss.NextSegID, Segments: ids})
	if err != nil {
		return err
	}
	tmp := filepath.Join(ss.Dir, "manifest.json.tmp")
	dst := filepath.Join(ss.Dir, "manifest.json")
	f, err := os.Create(tmp)
	if err != nil {
		return err
	}
	if _, err := f.Write(b); err != nil {
		f.Close()
		return err
	}
	if err := f.Sync(); err != nil {
		f.Close()
		return err
	}
	f.Close()
	return os.Rename(tmp, dst)
}

func (ss *SegmentSet) AddSegmentOnly(seg *DiskSegment, visible bool) error {
	if visible && ss.VisibleLen == len(ss.Segments) {
		ss.Segments = append(ss.Segments, seg)
		ss.VisibleLen = len(ss.Segments)
	} else {
		ss.Segments = append(ss.Segments, seg)
	}
	return ss.SaveManifest()
}

// MergePlan holds an immutable snapshot of segments selected for lock-free merging.
type MergePlan struct {
	Dir             string
	NewID           uint64
	NewTier         uint8
	FoundVis        bool
	Sources         []*DiskSegment
	SourceIDs       map[uint64]bool
	SourceLiveSnaps [][]uint64
}

// PlanMerge selects a tier with >= segMergeFanout segments and reserves NewID.
// Must be called under the index/server write lock.
func (ss *SegmentSet) PlanMerge() *MergePlan {
	if ss.Dir == "" {
		return nil
	}
	vis := ss.VisibleLen
	if vis > len(ss.Segments) {
		vis = len(ss.Segments)
	}
	var foundTier uint8
	var foundIdxs []int
	var foundVis bool
	for _, part := range []struct {
		start, end int
		isVis      bool
	}{{0, vis, true}, {vis, len(ss.Segments), false}} {
		counts := map[uint8][]int{}
		for i := part.start; i < part.end; i++ {
			t := ss.Segments[i].Header.Tier
			counts[t] = append(counts[t], i)
		}
		bestTier := uint8(255)
		for t, idxs := range counts {
			if len(idxs) >= segMergeFanout && t < bestTier {
				bestTier = t
				foundTier = t
				foundIdxs = idxs[:segMergeFanout]
				foundVis = part.isVis
			}
		}
		if foundIdxs != nil {
			break
		}
	}
	if foundIdxs == nil {
		return nil
	}
	sources := make([]*DiskSegment, len(foundIdxs))
	srcIDs := make(map[uint64]bool, len(foundIdxs))
	srcSnaps := make([][]uint64, len(foundIdxs))
	for i, idx := range foundIdxs {
		sources[i] = ss.Segments[idx]
		srcIDs[ss.Segments[idx].Header.ID] = true
		srcSnaps[i] = ss.Segments[idx].Live.Snapshot()
	}
	newID := ss.NextSegID
	ss.NextSegID++
	return &MergePlan{
		Dir:             ss.Dir,
		NewID:           newID,
		NewTier:         foundTier + 1,
		FoundVis:        foundVis,
		Sources:         sources,
		SourceIDs:       srcIDs,
		SourceLiveSnaps: srcSnaps,
	}
}

// CommitMerge atomically swaps the merged segment in place of plan.Sources,
// replaying any concurrent deletes that landed while the merge ran off-lock.
// Must be called under the index/server write lock.
func (ss *SegmentSet) CommitMerge(plan *MergePlan, merged *DiskSegment) error {
	// Verify all source segments are still present; otherwise abort stale merge
	// instead of duplicating documents.
	present := 0
	for _, s := range ss.Segments {
		if plan.SourceIDs[s.Header.ID] {
			present++
		}
	}
	if present != len(plan.Sources) {
		dir := merged.Dir
		merged.Close()
		_ = os.RemoveAll(dir)
		return nil
	}
	// Replay any deletes that occurred on source segments after PlanMerge.
	if len(plan.SourceLiveSnaps) == len(plan.Sources) {
		var killedIDs []string
		for si, src := range plan.Sources {
			oldWords := plan.SourceLiveSnaps[si]
			curWords := src.Live.Snapshot()
			for wi := 0; wi < len(oldWords) && wi < len(curWords); wi++ {
				diff := oldWords[wi] &^ curWords[wi]
				for diff != 0 {
					bit := uint32(0)
					for (diff & (1 << bit)) == 0 {
						bit++
					}
					docID := uint32(wi*64) + bit
					if id, err := src.ReadID(docID); err == nil && id != "" {
						killedIDs = append(killedIDs, id)
					}
					diff &^= 1 << bit
				}
			}
		}
		if len(killedIDs) > 0 {
			dirty := false
			for _, id := range killedIDs {
				if d, ok := merged.FindLiveID(id); ok {
					if merged.Live.Kill(d) {
						dirty = true
					}
				}
			}
			if dirty {
				_ = merged.Live.Persist()
			}
		}
	}
	replaced := false
	removedVis := 0
	newList := make([]*DiskSegment, 0, len(ss.Segments)-len(plan.Sources)+1)
	for i, s := range ss.Segments {
		if plan.SourceIDs[s.Header.ID] {
			if !replaced {
				newList = append(newList, merged)
				replaced = true
			}
			if i < ss.VisibleLen {
				removedVis++
			}
			continue
		}
		newList = append(newList, s)
	}
	if !replaced {
		newList = append(newList, merged)
	}
	ss.Segments = newList
	if removedVis > 0 {
		ss.VisibleLen = ss.VisibleLen - removedVis + 1
	}
	if err := ss.SaveManifest(); err != nil {
		return err
	}
	for _, old := range plan.Sources {
		old.Close()
		_ = os.RemoveAll(old.Dir)
	}
	if lim := debug.SetMemoryLimit(-1); lim > 0 && lim <= 200<<20 {
		debug.FreeOSMemory()
	}
	return nil
}

func (ss *SegmentSet) AddAndMaybeMerge(seg *DiskSegment, visible bool) error {
	if visible && ss.VisibleLen == len(ss.Segments) {
		ss.Segments = append(ss.Segments, seg)
		ss.VisibleLen = len(ss.Segments)
	} else {
		ss.Segments = append(ss.Segments, seg)
	}
	if err := ss.SaveManifest(); err != nil {
		return err
	}
	return ss.maybeMergeTiers()
}

func (ss *SegmentSet) maybeMergeTiers() error {
	if ss.Dir == "" {
		return nil
	}
	for {
		vis := ss.VisibleLen
		if vis > len(ss.Segments) {
			vis = len(ss.Segments)
		}
		var foundTier uint8
		var foundIdxs []int
		var foundVis bool
		for _, part := range []struct {
			start, end int
			isVis      bool
		}{{0, vis, true}, {vis, len(ss.Segments), false}} {
			counts := map[uint8][]int{}
			for i := part.start; i < part.end; i++ {
				t := ss.Segments[i].Header.Tier
				counts[t] = append(counts[t], i)
			}
			bestTier := uint8(255)
			for t, idxs := range counts {
				if len(idxs) >= segMergeFanout && t < bestTier {
					bestTier = t
					foundTier = t
					foundIdxs = idxs[:segMergeFanout]
					foundVis = part.isVis
				}
			}
			if foundIdxs != nil {
				break
			}
		}
		if foundIdxs == nil {
			break
		}
		sources := make([]*DiskSegment, len(foundIdxs))
		for i, idx := range foundIdxs {
			sources[i] = ss.Segments[idx]
		}
		newID := ss.NextSegID
		ss.NextSegID++
		merged, err := MergeSegments(ss.Dir, newID, foundTier+1, sources)
		if err != nil {
			return err
		}
		removeSet := make(map[int]struct{}, len(foundIdxs))
		for _, idx := range foundIdxs {
			removeSet[idx] = struct{}{}
		}
		firstPos := foundIdxs[0]
		newList := make([]*DiskSegment, 0, len(ss.Segments)-segMergeFanout+1)
		for i, s := range ss.Segments {
			if i == firstPos {
				newList = append(newList, merged)
			}
			if _, rm := removeSet[i]; !rm {
				newList = append(newList, s)
			}
		}
		ss.Segments = newList
		if foundVis {
			ss.VisibleLen = ss.VisibleLen - segMergeFanout + 1
		}
		if err := ss.SaveManifest(); err != nil {
			return err
		}
		for _, old := range sources {
			old.Close()
			_ = os.RemoveAll(old.Dir)
		}
		if lim := debug.SetMemoryLimit(-1); lim > 0 && lim <= 200<<20 {
			debug.FreeOSMemory()
		}
	}
	return nil
}

// MemtableFlushDocs returns the memtable flush threshold for Go based on the memory budget.
func MemtableFlushDocs(budgetBytes uint64) int {
	if raw := strings.TrimSpace(os.Getenv("SLOP_MEMTABLE_DOCS")); raw != "" {
		if n, err := strconv.Atoi(raw); err == nil {
			return n
		}
	}
	if budgetBytes == 0 {
		return 24000
	}
	mib := budgetBytes / (1 << 20)
	switch {
	case mib <= 96:
		return 500
	case mib <= 192:
		return 1000
	case mib <= 384:
		return 3000
	case mib <= 768:
		return 6000
	case mib <= 1536:
		return 10000
	default:
		return 16000
	}
}
