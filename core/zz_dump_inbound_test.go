package core

// Test-only recorder for the Rust port (rust/DECISIONS.md ADR-003). Not part of the
// v2node build. Run:
//   DUMP_NODES=<dir of node JSON fixtures> DUMP_OUT=<out dir> go test ./core -run TestDumpInbounds -count=1
// For each fixture it serves the JSON as the panel's /api/v2/server/config, parses it
// through the real panel client, then records the NodeInfo, buildInbound and
// GetCustomConfig results (or their errors).

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"context"

	panel "github.com/wyx2685/v2node/api/v2board"
	"github.com/wyx2685/v2node/conf"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"
)

func TestDumpInbounds(t *testing.T) {
	in, out := os.Getenv("DUMP_NODES"), os.Getenv("DUMP_OUT")
	if in == "" || out == "" {
		t.Skip("DUMP_NODES / DUMP_OUT not set")
	}
	if err := os.MkdirAll(out, 0o755); err != nil {
		t.Fatal(err)
	}
	files, _ := filepath.Glob(filepath.Join(in, "*.json"))
	pj := protojson.MarshalOptions{Multiline: true, Indent: "  "}
	pjs := func(m proto.Message) json.RawMessage {
		b, err := pj.Marshal(m)
		if err != nil {
			return json.RawMessage(`"marshal error: ` + strings.ReplaceAll(err.Error(), `"`, `'`) + `"`)
		}
		return b
	}
	for _, f := range files {
		name := strings.TrimSuffix(filepath.Base(f), ".json")
		body, _ := os.ReadFile(f)
		// fixtures name their test certificate as @CERTS@/test.crt so they work on any OS
		certs, _ := filepath.Abs(filepath.Join(in, "certs"))
		body = []byte(strings.ReplaceAll(string(body), "@CERTS@", filepath.ToSlash(certs)))
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Content-Type", "application/json")
			w.Write(body)
		}))
		rc := 0
		cli, _ := panel.New(&conf.NodeConfig{APIHost: srv.URL, NodeID: 50, Key: "k", Timeout: 5, RetryCount: &rc})
		rec := map[string]any{}
		node, err := cli.GetNodeInfo(context.Background())
		srv.Close()
		if err != nil {
			rec["node_info_err"] = err.Error()
		} else {
			// the tag embeds the random httptest URL: normalise it
			node.Tag = strings.Replace(node.Tag, srv.URL, "http://panel", 1)
			rec["node_info"] = node
			ib, err := buildInbound(node, node.Tag)
			if err != nil {
				rec["inbound_err"] = err.Error()
			} else {
				rec["inbound"] = pjs(ib)
			}
			d, outs, r, err := GetCustomConfig([]*panel.NodeInfo{node})
			if err != nil {
				rec["custom_err"] = err.Error()
			} else {
				ob := []json.RawMessage{}
				for _, o := range outs {
					ob = append(ob, pjs(o))
				}
				rec["custom"] = map[string]any{"dns": pjs(d), "outbounds": ob, "router": pjs(r)}
			}
		}
		b, _ := json.MarshalIndent(rec, "", "  ")
		if err := os.WriteFile(filepath.Join(out, name+".json"), b, 0o644); err != nil {
			t.Fatal(err)
		}
		t.Logf("%s: recorded", name)
	}
}
