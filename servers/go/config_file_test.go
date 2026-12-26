package main

import "testing"

func TestParseFlatYAML(t *testing.T) {
	yml := `
# OpenSearch config
cluster.name: prod-search
node.name: "node-1"
network:
  host: 0.0.0.0 # bind all
http:
  port: 9205
path.data: /var/lib/slop
discovery.seed_hosts:
  - 10.0.0.1:9300
  - 10.0.0.2:9300
node.roles: [cluster_manager, data]
node.attr.zone: eu-west-1
`
	m := parseFlatYAML(yml)
	want := map[string]string{
		"cluster.name":         "prod-search",
		"node.name":            "node-1",
		"network.host":         "0.0.0.0",
		"http.port":            "9205",
		"path.data":            "/var/lib/slop",
		"discovery.seed_hosts": "10.0.0.1:9300,10.0.0.2:9300",
		"node.roles":           "cluster_manager,data",
		"node.attr.zone":       "eu-west-1",
	}
	for k, w := range want {
		if got := m[k]; got != w {
			t.Errorf("parseFlatYAML[%q] = %q, want %q", k, got, w)
		}
	}
}
