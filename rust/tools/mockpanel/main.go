// mockpanel is a fake V2board panel for v2node equivalence tests (ADR-003).
//
// It serves node config, user list and alive list from a fixture directory,
// honours ETag / If-None-Match like the real panel, answers msgpack when asked,
// and appends every request it receives to a JSONL log so the Go original and
// the Rust port can be compared request by request.
//
// Control endpoints (not part of the V2board API):
//
//	POST /_mock/scenario?name=<dir>   switch fixture set (relative to -fixtures)
//	POST /_mock/fail?path=<p>&status=<code>&delay_ms=<n>&count=<n>   inject failures
//	POST /_mock/reset                 clear injected failures
package main

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"log"
	"net/http"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"sync"
	"time"

	"github.com/vmihailenco/msgpack/v5"
)

type userInfo struct {
	Id          int    `json:"id" msgpack:"id"`
	Uuid        string `json:"uuid" msgpack:"uuid"`
	SpeedLimit  int    `json:"speed_limit" msgpack:"speed_limit"`
	DeviceLimit int    `json:"device_limit" msgpack:"device_limit"`
}

type userList struct {
	Users []userInfo `json:"users" msgpack:"users"`
}

type failRule struct {
	Status  int
	DelayMS int
	Count   int // remaining; -1 = forever
}

type server struct {
	mu       sync.Mutex
	root     string
	scenario string
	logF     *os.File
	seq      int
	fails    map[string]*failRule
	start    time.Time
}

type logEntry struct {
	Seq      int               `json:"seq"`
	TMs      int64             `json:"t_ms"`
	Scenario string            `json:"scenario"`
	Method   string            `json:"method"`
	Path     string            `json:"path"`
	Query    map[string]string `json:"query"`
	Headers  map[string]string `json:"headers"`
	Body     json.RawMessage   `json:"body,omitempty"`
	BodyRaw  string            `json:"body_raw,omitempty"`
	Status   int               `json:"status"`
	Injected bool              `json:"injected,omitempty"`
}

// headers worth comparing between implementations
var keptHeaders = []string{"User-Agent", "If-None-Match", "X-Response-Format", "Content-Type", "Accept", "Accept-Encoding"}

func main() {
	addr := flag.String("addr", "127.0.0.1:18080", "listen address")
	root := flag.String("fixtures", "fixtures", "fixture root directory")
	scenario := flag.String("scenario", "basic", "initial scenario directory")
	logPath := flag.String("log", "requests.jsonl", "request log (JSONL, appended)")
	flag.Parse()

	f, err := os.OpenFile(*logPath, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o644)
	if err != nil {
		log.Fatal(err)
	}
	s := &server{root: *root, scenario: *scenario, logF: f, fails: map[string]*failRule{}, start: time.Now()}

	mux := http.NewServeMux()
	mux.HandleFunc("/api/v2/server/config", s.wrap(s.nodeConfig))
	mux.HandleFunc("/api/v1/server/UniProxy/user", s.wrap(s.users))
	mux.HandleFunc("/api/v1/server/UniProxy/alivelist", s.wrap(s.aliveList))
	mux.HandleFunc("/api/v1/server/UniProxy/push", s.wrap(s.accept))
	mux.HandleFunc("/api/v1/server/UniProxy/alive", s.wrap(s.accept))
	mux.HandleFunc("/_mock/scenario", s.setScenario)
	mux.HandleFunc("/_mock/fail", s.setFail)
	mux.HandleFunc("/_mock/reset", s.resetFails)
	mux.HandleFunc("/", s.wrap(func(w http.ResponseWriter, r *http.Request, _ []byte) int {
		http.NotFound(w, r)
		return 404
	}))

	log.Printf("mockpanel listening on %s, fixtures=%s scenario=%s log=%s", *addr, *root, *scenario, *logPath)
	log.Fatal(http.ListenAndServe(*addr, mux))
}

type handler func(w http.ResponseWriter, r *http.Request, body []byte) int

func (s *server) wrap(h handler) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		arrived := time.Since(s.start).Milliseconds()
		body, _ := io.ReadAll(r.Body)
		s.mu.Lock()
		rule := s.fails[r.URL.Path]
		injected := false
		var delay time.Duration
		status := 0
		if rule != nil && rule.Count != 0 {
			injected = true
			delay = time.Duration(rule.DelayMS) * time.Millisecond
			status = rule.Status
			if rule.Count > 0 {
				rule.Count--
			}
		}
		s.mu.Unlock()

		if injected {
			if delay > 0 {
				time.Sleep(delay)
			}
			if status == 0 {
				status = 500
			}
			w.WriteHeader(status)
		} else {
			status = h(w, r, body)
		}
		s.record(r, body, status, injected, arrived)
	}
}

func (s *server) record(r *http.Request, body []byte, status int, injected bool, arrived int64) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.seq++
	q := map[string]string{}
	for k, v := range r.URL.Query() {
		q[k] = v[0]
	}
	h := map[string]string{}
	for _, k := range keptHeaders {
		if v := r.Header.Get(k); v != "" || k == "If-None-Match" && len(r.Header.Values(k)) > 0 {
			h[k] = v
		}
	}
	e := logEntry{
		Seq: s.seq, TMs: arrived, Scenario: s.scenario,
		Method: r.Method, Path: r.URL.Path, Query: q, Headers: h, Status: status, Injected: injected,
	}
	if len(body) > 0 {
		if json.Valid(body) {
			e.Body = canonicalJSON(body)
		} else {
			e.BodyRaw = string(body)
		}
	}
	b, _ := json.Marshal(e)
	s.logF.Write(append(b, '\n'))
}

// canonicalJSON re-encodes with sorted object keys so map order in Go and Rust does not matter.
func canonicalJSON(b []byte) json.RawMessage {
	var v any
	dec := json.NewDecoder(bytes.NewReader(b))
	dec.UseNumber()
	if err := dec.Decode(&v); err != nil {
		return b
	}
	out, err := json.Marshal(sortArrays(v))
	if err != nil {
		return b
	}
	return out
}

// sortArrays sorts arrays of strings (e.g. online IP lists) so their order is not compared;
// encoding/json already sorts map keys.
func sortArrays(v any) any {
	switch t := v.(type) {
	case map[string]any:
		for k, x := range t {
			t[k] = sortArrays(x)
		}
	case []any:
		allStr := true
		for i, x := range t {
			t[i] = sortArrays(x)
			if _, ok := x.(string); !ok {
				allStr = false
			}
		}
		if allStr {
			sort.Slice(t, func(i, j int) bool { return t[i].(string) < t[j].(string) })
		}
	}
	return v
}

func (s *server) fixture(name string) ([]byte, error) {
	s.mu.Lock()
	dir := filepath.Join(s.root, s.scenario)
	s.mu.Unlock()
	return os.ReadFile(filepath.Join(dir, name))
}

func etagOf(b []byte) string {
	h := sha256.Sum256(b)
	return `"` + hex.EncodeToString(h[:8]) + `"`
}

func (s *server) nodeConfig(w http.ResponseWriter, r *http.Request, _ []byte) int {
	id := r.URL.Query().Get("node_id")
	b, err := s.fixture("node_" + id + ".json")
	if err != nil {
		b, err = s.fixture("node.json")
	}
	if err != nil {
		http.Error(w, `{"message":"node not found"}`, 500)
		return 500
	}
	return serveWithEtag(w, r, b, "application/json")
}

func (s *server) users(w http.ResponseWriter, r *http.Request, _ []byte) int {
	b, err := s.fixture("users.json")
	if err != nil {
		http.Error(w, `{"message":"no users"}`, 500)
		return 500
	}
	_, forceJSON := s.fixture("force_json")
	if r.Header.Get("X-Response-Format") == "msgpack" && forceJSON != nil {
		var ul userList
		if err := json.Unmarshal(b, &ul); err != nil {
			http.Error(w, err.Error(), 500)
			return 500
		}
		mp, err := msgpack.Marshal(&ul)
		if err != nil {
			http.Error(w, err.Error(), 500)
			return 500
		}
		// ETag computed on the JSON fixture so it is stable across formats
		etag := etagOf(b)
		if r.Header.Get("If-None-Match") == etag {
			w.WriteHeader(304)
			return 304
		}
		w.Header().Set("ETag", etag)
		w.Header().Set("Content-Type", "application/x-msgpack")
		w.Write(mp)
		return 200
	}
	return serveWithEtag(w, r, b, "application/json")
}

func (s *server) aliveList(w http.ResponseWriter, r *http.Request, _ []byte) int {
	b, err := s.fixture("alive.json")
	if err != nil {
		b = []byte(`{"alive":{}}`)
	}
	w.Header().Set("Content-Type", "application/json")
	w.Write(b)
	return 200
}

func (s *server) accept(w http.ResponseWriter, r *http.Request, _ []byte) int {
	w.Header().Set("Content-Type", "application/json")
	w.Write([]byte(`{"data":true}`))
	return 200
}

func serveWithEtag(w http.ResponseWriter, r *http.Request, b []byte, ct string) int {
	etag := etagOf(b)
	if r.Header.Get("If-None-Match") == etag {
		w.WriteHeader(304)
		return 304
	}
	w.Header().Set("ETag", etag)
	w.Header().Set("Content-Type", ct)
	w.Write(b)
	return 200
}

func (s *server) setScenario(w http.ResponseWriter, r *http.Request) {
	name := r.URL.Query().Get("name")
	if _, err := os.Stat(filepath.Join(s.root, name)); err != nil {
		http.Error(w, "no such scenario", 400)
		return
	}
	s.mu.Lock()
	s.scenario = name
	s.mu.Unlock()
	fmt.Fprintf(w, "scenario=%s\n", name)
}

func (s *server) setFail(w http.ResponseWriter, r *http.Request) {
	q := r.URL.Query()
	status, _ := strconv.Atoi(q.Get("status"))
	delay, _ := strconv.Atoi(q.Get("delay_ms"))
	count := -1
	if c := q.Get("count"); c != "" {
		count, _ = strconv.Atoi(c)
	}
	s.mu.Lock()
	s.fails[q.Get("path")] = &failRule{Status: status, DelayMS: delay, Count: count}
	s.mu.Unlock()
	fmt.Fprintf(w, "fail %s status=%d delay_ms=%d count=%d\n", q.Get("path"), status, delay, count)
}

func (s *server) resetFails(w http.ResponseWriter, r *http.Request) {
	s.mu.Lock()
	s.fails = map[string]*failRule{}
	s.mu.Unlock()
	fmt.Fprintln(w, "reset")
}
