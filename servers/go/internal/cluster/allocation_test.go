package cluster

import "testing"

func testNode(id, name, zone string) NodeInfo {
	return NodeInfo{
		ID:            id,
		Name:          name,
		Roles:         []string{"cluster_manager", "data", "ingest"},
		Attrs:         map[string]string{"zone": zone},
		HTTPAddr:      "127.0.0.1:9200",
		TransportAddr: "127.0.0.1:9300",
		ClusterName:   "test-cluster",
	}
}

func testSnapshot(nodes ...NodeInfo) Snapshot {
	snap := Snapshot{
		MultiNode:   true,
		ClusterName: "test-cluster",
		ClusterUUID: "uuid-1",
		HasQuorum:   true,
		Nodes:       nodes,
	}
	if len(nodes) > 0 {
		snap.Local = nodes[0]
		snap.ManagerID = nodes[0].ID
	}
	return snap
}

func TestExpandReplicas(t *testing.T) {
	cases := []struct {
		spec   string
		nodes  int
		want   int
		wantOK bool
	}{
		{"0-all", 4, 3, true},
		{"0-all", 1, 0, true},
		{"0-1", 4, 1, true},
		{"1-3", 2, 1, true},
		{"2-4", 2, 2, true},
		{"false", 4, 0, false},
		{"", 4, 0, false},
		{"bad", 4, 0, false},
	}
	for _, tc := range cases {
		got, ok := ExpandReplicas(tc.spec, tc.nodes)
		if ok != tc.wantOK || got != tc.want {
			t.Errorf("ExpandReplicas(%q, %d) = (%d, %v), want (%d, %v)", tc.spec, tc.nodes, got, ok, tc.want, tc.wantOK)
		}
	}
}

func TestZoneAwarenessSeparatesPrimaryAndReplica(t *testing.T) {
	snap := testSnapshot(
		testNode("n1", "dc1-a", "dc1"),
		testNode("n2", "dc1-b", "dc1"),
		testNode("n3", "dc2-a", "dc2"),
		testNode("n4", "dc2-b", "dc2"),
	)
	cfg := AllocationSettings{
		ClusterEnable: "all",
		AwarenessAttr: "zone",
		ForcedZones:   []string{"dc1", "dc2"},
	}
	alloc := AllocateIndex(snap, "orders", 3, 1, cfg)
	if len(alloc.Shards) != 3 {
		t.Fatalf("expected 3 shards, got %d", len(alloc.Shards))
	}
	for s, copies := range alloc.Shards {
		if len(copies) != 2 {
			t.Fatalf("shard %d: expected 2 copies, got %d", s, len(copies))
		}
		if copies[0].State != "STARTED" || copies[1].State != "STARTED" {
			t.Fatalf("shard %d: expected both copies STARTED, got %+v", s, copies)
		}
		n0, _ := snap.NodeByID(copies[0].NodeID)
		n1, _ := snap.NodeByID(copies[1].NodeID)
		if n0.Attrs["zone"] == n1.Attrs["zone"] {
			t.Errorf("shard %d: primary (%s) and replica (%s) placed in same zone %q", s, n0.Name, n1.Name, n0.Attrs["zone"])
		}
	}
}

func TestForcedAwarenessNodeLeftOnDC2Outage(t *testing.T) {
	// Only dc1 nodes survive after dc2 outage.
	snap := testSnapshot(
		testNode("n1", "dc1-a", "dc1"),
		testNode("n2", "dc1-b", "dc1"),
	)
	cfg := AllocationSettings{
		ClusterEnable: "all",
		AwarenessAttr: "zone",
		ForcedZones:   []string{"dc1", "dc2"},
		Overrides: map[int]*AllocationOverride{
			0: {LeftNodeID: "n3"},
		},
	}
	alloc := AllocateIndex(snap, "dc2down", 1, 1, cfg)
	copies := alloc.Shards[0]
	if copies[0].State != "STARTED" || !copies[0].Primary {
		t.Fatalf("expected primary STARTED, got %+v", copies[0])
	}
	if copies[1].State != "UNASSIGNED" || copies[1].UnassignedReason != "NODE_LEFT" {
		t.Fatalf("expected replica UNASSIGNED/NODE_LEFT, got %+v", copies[1])
	}

	explain := ExplainUnassigned(snap, alloc, 0, false, cfg)
	if explain["can_allocate"] != "no" {
		t.Fatalf("expected can_allocate=no, got %v", explain["can_allocate"])
	}
	ui, _ := explain["unassigned_info"].(map[string]any)
	if ui["reason"] != "NODE_LEFT" {
		t.Fatalf("expected reason=NODE_LEFT, got %v", ui["reason"])
	}
	decs, _ := explain["node_allocation_decisions"].([]any)
	if len(decs) != 2 {
		t.Fatalf("expected 2 node decisions, got %d (%T)", len(decs), explain["node_allocation_decisions"])
	}
	for _, rawD := range decs {
		d, _ := rawD.(map[string]any)
		foundAwarenessNo := false
		for _, rawDec := range d["deciders"].([]any) {
			dec, _ := rawDec.(map[string]any)
			if dec["decider"] == "awareness" && dec["decision"] == "NO" {
				foundAwarenessNo = true
			}
		}
		if !foundAwarenessNo {
			t.Errorf("node %v missing awareness=NO decider: %+v", d["node_name"], d["deciders"])
		}
	}
}

func TestAllocationFiltersAndTotalShardsPerNode(t *testing.T) {
	snap := testSnapshot(
		testNode("n1", "dc1-a", "dc1"),
		testNode("n2", "dc2-a", "dc2"),
	)
	cfg := AllocationSettings{
		ClusterEnable:    "all",
		Exclude:          map[string][]string{"zone": {"dc2"}},
		TotalShardsLimit: 2,
	}
	alloc := AllocateIndex(snap, "filtered", 3, 0, cfg)
	started, unassigned := 0, 0
	for _, copies := range alloc.Shards {
		if copies[0].State == "STARTED" {
			if copies[0].NodeID != "n1" {
				t.Errorf("expected shard on n1 (dc2 excluded), got %s", copies[0].NodeID)
			}
			started++
		} else {
			unassigned++
		}
	}
	if started != 2 || unassigned != 1 {
		t.Fatalf("expected 2 started and 1 unassigned (limit=2), got %d started, %d unassigned", started, unassigned)
	}
}

func TestOpLogByteBound(t *testing.T) {
	m := &Manager{opLogMaxBytes: 1024}
	for i := int64(1); i <= 20; i++ {
		m.appendOpLogLocked(replicatedOp{
			Seq: i,
			Req: forwardedReq{
				RequestURI: "/idx/_bulk",
				Body:       make([]byte, 300),
			},
		})
	}
	if m.opLogBytes > 1024 {
		t.Fatalf("opLogBytes=%d exceeded cap 1024", m.opLogBytes)
	}
	if len(m.opLog) == 0 || m.opLog[len(m.opLog)-1].Seq != 20 {
		t.Fatalf("expected newest op seq=20 retained, got %d ops", len(m.opLog))
	}
	if m.opLog[0].Seq <= 1 {
		t.Fatalf("expected oldest ops to be evicted, first seq=%d", m.opLog[0].Seq)
	}
}
