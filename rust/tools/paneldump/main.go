// paneldump records what the original's panel client (api/v2board) sends and returns for canned
// panel responses: the raw request bytes, then the decoded result or error, and stdout.
// Usage (repo root, Linux): GOEXPERIMENT=jsonv2 go run ./rust/tools/paneldump <spec.jsonl> <out.jsonl>
//
// spec line: {"name", "node": {"ApiHost"?: "", "NodeID": 50, "ApiKey": "k", "RetryCount": 0, "Timeout": 5},
//
//	"steps": [{"call": "node|user|alive|push|online", "status": 200, "headers": {"K": "V"},
//	           "body": "text" | "body_b64": "...", "push": {"1": [2, 3]}, "online": {"1": ["ip"]}}]}
//
// Every step is one call on the same client (state such as ETags carries over).
package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"os"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"

	panel "github.com/wyx2685/v2node/api/v2board"
	"github.com/wyx2685/v2node/conf"
)

type step struct {
	Call    string              `json:"call"`
	Status  int                 `json:"status"`
	Headers map[string]string   `json:"headers"`
	Body    string              `json:"body"`
	BodyB64 string              `json:"body_b64"`
	BodyHex string              `json:"body_hex"`
	Push    map[string][]int64  `json:"push"`
	Online  map[string][]string `json:"online"`
	DelayMs int                 `json:"delay_ms"`
	Close   bool                `json:"close"`
	// Only a response (to a redirect hop or retry of the previous call), no call of its own.
	Skip bool `json:"skip"`
}

type nodeSpec struct {
	ApiHost    string
	NodeID     int
	ApiKey     string
	Timeout    int
	RetryCount *int
}

type spec struct {
	Name  string   `json:"name"`
	Node  nodeSpec `json:"node"`
	Steps []step    `json:"steps"`
}

type outStep struct {
	Request string `json:"request"`
	Result  any    `json:"result,omitempty"`
	Err     string `json:"err,omitempty"`
	Panic   string `json:"panic,omitempty"`
	Stdout  string `json:"stdout,omitempty"`
}

type outLine struct {
	Name  string    `json:"name"`
	Steps []outStep `json:"steps"`
}

// server answers each request with the next canned response and keeps the raw request.
type server struct {
	ln       net.Listener
	mu       sync.Mutex
	pending  []step
	requests chan string
}

func (s *server) serve() {
	for {
		c, err := s.ln.Accept()
		if err != nil {
			return
		}
		go s.conn(c)
	}
}

func (s *server) conn(c net.Conn) {
	defer c.Close()
	r := bufio.NewReader(c)
	for {
		var head bytes.Buffer
		length := 0
		for {
			line, err := r.ReadString('\n')
			if err != nil {
				return
			}
			head.WriteString(line)
			if l := strings.ToLower(line); strings.HasPrefix(l, "content-length:") {
				length, _ = strconv.Atoi(strings.TrimSpace(line[len("content-length:"):]))
			}
			if line == "\r\n" {
				break
			}
		}
		body := make([]byte, length)
		if _, err := io.ReadFull(r, body); err != nil {
			return
		}
		s.mu.Lock()
		if len(s.pending) == 0 {
			s.mu.Unlock()
			return
		}
		st := s.pending[0]
		s.pending = s.pending[1:]
		s.mu.Unlock()
		s.requests <- head.String() + string(body)
		if st.DelayMs > 0 {
			time.Sleep(time.Duration(st.DelayMs) * time.Millisecond)
		}
		if st.Close {
			return
		}
		payload := []byte(st.Body)
		if st.BodyHex != "" {
			payload, _ = hex.DecodeString(st.BodyHex)
		}
		if st.BodyB64 != "" {
			payload, _ = base64.StdEncoding.DecodeString(st.BodyB64)
		}
		status := st.Status
		if status == 0 {
			status = 200
		}
		var resp bytes.Buffer
		fmt.Fprintf(&resp, "HTTP/1.1 %d %s\r\n", status, statusText(status))
		keys := make([]string, 0, len(st.Headers))
		for k := range st.Headers {
			keys = append(keys, k)
		}
		sort.Strings(keys)
		for _, k := range keys {
			fmt.Fprintf(&resp, "%s: %s\r\n", k, strings.ReplaceAll(st.Headers[k], "@HOST", "http://"+s.ln.Addr().String()))
		}
		fmt.Fprintf(&resp, "Content-Length: %d\r\n\r\n", len(payload))
		resp.Write(payload)
		if _, err := c.Write(resp.Bytes()); err != nil {
			return
		}
	}
}

func statusText(code int) string {
	switch code {
	case 200:
		return "OK"
	case 304:
		return "Not Modified"
	case 404:
		return "Not Found"
	case 500:
		return "Internal Server Error"
	case 502:
		return "Bad Gateway"
	}
	return "Status"
}

// captureStdout runs f with os.Stdout redirected and returns what it printed.
func captureStdout(f func()) string {
	old := os.Stdout
	rp, wp, _ := os.Pipe()
	os.Stdout = wp
	done := make(chan string)
	go func() {
		b, _ := io.ReadAll(rp)
		done <- string(b)
	}()
	f()
	wp.Close()
	os.Stdout = old
	return <-done
}

func describeNode(n *panel.NodeInfo) any {
	if n == nil {
		return "nil"
	}
	out := map[string]any{
		"Id": n.Id, "Type": n.Type, "Security": n.Security, "Tag": n.Tag,
		"PushInterval": int64(n.PushInterval), "PullInterval": int64(n.PullInterval),
	}
	if n.Common != nil {
		c := *n.Common
		if c.NetworkSettings == nil {
			out["NetworkSettings"] = nil
		} else {
			out["NetworkSettings"] = string(c.NetworkSettings)
		}
		c.NetworkSettings = nil
		out["Common"] = c
	}
	return out
}

func main() {
	in, err := os.ReadFile(os.Args[1])
	if err != nil {
		panic(err)
	}
	out, err := os.Create(os.Args[2])
	if err != nil {
		panic(err)
	}
	defer out.Close()
	enc := json.NewEncoder(out)
	for _, line := range strings.Split(string(in), "\n") {
		if strings.TrimSpace(line) == "" {
			continue
		}
		var sp spec
		if err := json.Unmarshal([]byte(line), &sp); err != nil {
			panic(fmt.Sprintf("%s: %v", line, err))
		}
		ln, err := net.Listen("tcp", "127.0.0.1:0")
		if err != nil {
			panic(err)
		}
		srv := &server{ln: ln, pending: append([]step(nil), sp.Steps...), requests: make(chan string, len(sp.Steps)+4)}
		go srv.serve()
		host := "http://" + ln.Addr().String()
		nc := conf.NodeConfig{APIHost: sp.Node.ApiHost, NodeID: sp.Node.NodeID, Key: sp.Node.ApiKey, Timeout: sp.Node.Timeout, RetryCount: sp.Node.RetryCount}
		if nc.APIHost == "" {
			nc.APIHost = host
		} else {
			nc.APIHost = strings.ReplaceAll(nc.APIHost, "@HOST", host)
		}
		client, _ := panel.New(&nc)
		res := outLine{Name: sp.Name}
		for _, st := range sp.Steps {
			if st.Skip {
				continue
			}
			var o outStep
			o.Stdout = captureStdout(func() {
				defer func() {
					if r := recover(); r != nil {
						o.Panic = fmt.Sprint(r)
					}
				}()
				ctx := context.Background()
				var e error
				switch st.Call {
				case "node":
					var n *panel.NodeInfo
					n, e = client.GetNodeInfo(ctx)
					if e == nil {
						o.Result = describeNode(n)
					}
				case "user":
					var u []panel.UserInfo
					u, e = client.GetUserList(ctx)
					if e == nil {
						if u == nil {
							o.Result = "nil"
						} else {
							o.Result = u
						}
					}
				case "alive":
					var a map[int]int
					a, e = client.GetUserAlive(ctx)
					if e == nil {
						if a == nil {
							o.Result = "nil"
						} else {
							o.Result = a
						}
					}
				case "push":
					var t []panel.UserTraffic
					keys := make([]string, 0, len(st.Push))
					for k := range st.Push {
						keys = append(keys, k)
					}
					sort.Strings(keys)
					for _, k := range keys {
						id, _ := strconv.Atoi(k)
						t = append(t, panel.UserTraffic{UID: id, Upload: st.Push[k][0], Download: st.Push[k][1]})
					}
					e = client.ReportUserTraffic(ctx, t)
				case "online":
					data := map[int][]string{}
					for k, v := range st.Online {
						id, _ := strconv.Atoi(k)
						data[id] = v
					}
					e = client.ReportNodeOnlineUsers(ctx, &data)
				}
				if e != nil {
					o.Err = strings.ReplaceAll(e.Error(), host, "@HOST")
				}
				if o.Result != nil {
					b, _ := json.Marshal(o.Result)
					o.Result = json.RawMessage(strings.ReplaceAll(string(b), host, "@HOST"))
				}
			})
			for more := true; more; {
				select {
				case req := <-srv.requests:
					o.Request += strings.ReplaceAll(req, ln.Addr().String(), "@ADDR")
				default:
					more = false
				}
			}
			res.Steps = append(res.Steps, o)
		}
		ln.Close()
		if err := enc.Encode(res); err != nil {
			panic(err)
		}
	}
}
