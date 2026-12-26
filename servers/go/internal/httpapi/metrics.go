package httpapi

import (
	"fmt"
	"net/http"
	"sort"
	"strings"
	"time"

	"slopensearch/internal/model"
)

func promEscapeLabel(s string) string {
	s = strings.ReplaceAll(s, `\`, `\\`)
	s = strings.ReplaceAll(s, `"`, `\"`)
	s = strings.ReplaceAll(s, "\n", `\n`)
	return s
}

func (s *Server) handleMetrics(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodGet && r.Method != http.MethodHead {
		methodNotAllowed(w, r, "GET", "HEAD")
		return
	}
	s.mu.RLock()
	names := make([]string, 0, len(s.Indices))
	for k := range s.Indices {
		names = append(names, k)
	}
	sort.Strings(names)

	type idxMetric struct {
		name     string
		docs     int
		segments int
		bytes    int64
	}
	perIndex := make([]idxMetric, 0, len(names))
	totalDocs := 0
	clusterStatus := "green"
	for _, n := range names {
		idx := s.Indices[n]
		docs := len(idx.Docs)
		segs := 0
		var segBytes int64
		if idx.Segments != nil {
			segs = len(idx.Segments.Segments)
			docs = idx.Segments.LiveCount() + len(idx.Docs)
			for _, seg := range idx.Segments.Segments {
				segBytes += int64(seg.Header.NumDocs) * 128
			}
		}
		if idx.NumReplicas() > 0 && clusterStatus == "green" {
			clusterStatus = "yellow"
		}
		totalDocs += docs
		perIndex = append(perIndex, idxMetric{
			name:     n,
			docs:     docs,
			segments: segs,
			bytes:    segBytes,
		})
	}
	repoCount := len(s.SnapshotRepos)
	s.mu.RUnlock()

	limitBytes, usedBytes, tripped := s.breaker.stats()
	uptime := time.Since(s.startTime).Seconds()

	var b strings.Builder
	b.Grow(2048)

	b.WriteString("# HELP slopensearch_up Whether the SlopenSearch server is up.\n")
	b.WriteString("# TYPE slopensearch_up gauge\n")
	b.WriteString("slopensearch_up 1\n")

	b.WriteString("# HELP slopensearch_info Build and engine metadata.\n")
	b.WriteString("# TYPE slopensearch_info gauge\n")
	fmt.Fprintf(&b, "slopensearch_info{version=\"%s\",engine=\"go\",node=\"%s\"} 1\n",
		promEscapeLabel(model.NodeVersion), promEscapeLabel(model.NodeName))

	b.WriteString("# HELP slopensearch_uptime_seconds Server uptime in seconds.\n")
	b.WriteString("# TYPE slopensearch_uptime_seconds gauge\n")
	fmt.Fprintf(&b, "slopensearch_uptime_seconds %.3f\n", uptime)

	b.WriteString("# HELP slopensearch_cluster_status Cluster health status (1 for active status).\n")
	b.WriteString("# TYPE slopensearch_cluster_status gauge\n")
	for _, st := range []string{"green", "yellow", "red"} {
		val := 0
		if st == clusterStatus {
			val = 1
		}
		fmt.Fprintf(&b, "slopensearch_cluster_status{status=\"%s\"} %d\n", st, val)
	}

	b.WriteString("# HELP slopensearch_indices_total Total number of indices.\n")
	b.WriteString("# TYPE slopensearch_indices_total gauge\n")
	fmt.Fprintf(&b, "slopensearch_indices_total %d\n", len(perIndex))

	b.WriteString("# HELP slopensearch_docs_total Total number of live documents across all indices.\n")
	b.WriteString("# TYPE slopensearch_docs_total gauge\n")
	fmt.Fprintf(&b, "slopensearch_docs_total %d\n", totalDocs)

	if len(perIndex) > 0 {
		b.WriteString("# HELP slopensearch_index_docs Number of live documents per index.\n")
		b.WriteString("# TYPE slopensearch_index_docs gauge\n")
		for _, m := range perIndex {
			fmt.Fprintf(&b, "slopensearch_index_docs{index=\"%s\"} %d\n", promEscapeLabel(m.name), m.docs)
		}
		b.WriteString("# HELP slopensearch_index_segments Number of disk segments per index.\n")
		b.WriteString("# TYPE slopensearch_index_segments gauge\n")
		for _, m := range perIndex {
			fmt.Fprintf(&b, "slopensearch_index_segments{index=\"%s\"} %d\n", promEscapeLabel(m.name), m.segments)
		}
		b.WriteString("# HELP slopensearch_index_store_bytes On-disk segment store size in bytes per index.\n")
		b.WriteString("# TYPE slopensearch_index_store_bytes gauge\n")
		for _, m := range perIndex {
			fmt.Fprintf(&b, "slopensearch_index_store_bytes{index=\"%s\"} %d\n", promEscapeLabel(m.name), m.bytes)
		}
	}

	b.WriteString("# HELP slopensearch_memory_used_bytes Estimated process memory usage in bytes.\n")
	b.WriteString("# TYPE slopensearch_memory_used_bytes gauge\n")
	fmt.Fprintf(&b, "slopensearch_memory_used_bytes %d\n", usedBytes)

	b.WriteString("# HELP slopensearch_memory_limit_bytes Parent circuit breaker memory limit in bytes.\n")
	b.WriteString("# TYPE slopensearch_memory_limit_bytes gauge\n")
	fmt.Fprintf(&b, "slopensearch_memory_limit_bytes %d\n", limitBytes)

	b.WriteString("# HELP slopensearch_memory_breaker_tripped_total Total number of parent circuit breaker trips.\n")
	b.WriteString("# TYPE slopensearch_memory_breaker_tripped_total counter\n")
	fmt.Fprintf(&b, "slopensearch_memory_breaker_tripped_total %d\n", tripped)

	b.WriteString("# HELP slopensearch_http_requests_total Total HTTP requests handled.\n")
	b.WriteString("# TYPE slopensearch_http_requests_total counter\n")
	fmt.Fprintf(&b, "slopensearch_http_requests_total %d\n", s.httpRequestsTotal.Load())

	b.WriteString("# HELP slopensearch_search_requests_total Total search requests handled.\n")
	b.WriteString("# TYPE slopensearch_search_requests_total counter\n")
	fmt.Fprintf(&b, "slopensearch_search_requests_total %d\n", s.searchRequestsTotal.Load())

	b.WriteString("# HELP slopensearch_index_requests_total Total document write/bulk requests handled.\n")
	b.WriteString("# TYPE slopensearch_index_requests_total counter\n")
	fmt.Fprintf(&b, "slopensearch_index_requests_total %d\n", s.indexRequestsTotal.Load())

	b.WriteString("# HELP slopensearch_snapshot_repositories_total Number of registered snapshot repositories.\n")
	b.WriteString("# TYPE slopensearch_snapshot_repositories_total gauge\n")
	fmt.Fprintf(&b, "slopensearch_snapshot_repositories_total %d\n", repoCount)

	w.Header().Set("Content-Type", "text/plain; version=0.0.4; charset=utf-8")
	w.WriteHeader(200)
	_, _ = w.Write([]byte(b.String()))
}
