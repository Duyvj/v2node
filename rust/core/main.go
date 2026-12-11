// Command v2node-core is the Go data plane of the Rust v2node (ADR-001, ADR-011, ADR-016):
// xray-core, the limiter, the inbound and user builders and ACME (lego), driven by the Rust
// control plane over gRPC on a Unix socket. Every operation calls the original packages.
//
//	v2node-core --socket <path>
//
// It exits when its stdin closes (the Rust parent is gone). SIGINT and SIGTERM are ignored: the
// parent handles them, as the original does, and closes stdin.
package main

import (
	"context"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"net"
	"net/http"
	_ "net/http/pprof"
	"os"
	"os/signal"
	"sync"
	"syscall"

	log "github.com/sirupsen/logrus"
	panel "github.com/wyx2685/v2node/api/v2board"
	"github.com/wyx2685/v2node/conf"
	"github.com/wyx2685/v2node/core"
	"github.com/wyx2685/v2node/limiter"
	"github.com/wyx2685/v2node/node"
	"google.golang.org/grpc"
)

// NodeRaw is a config response body: the core rebuilds the original's NodeInfo from it.
type NodeRaw struct {
	Body    []byte `json:"body"`
	APIHost string `json:"api_host"`
	NodeID  int    `json:"node_id"`
	// DisableSniffing is the v1.0.1 per-node option (not in the original).
	DisableSniffing bool `json:"disable_sniffing,omitempty"`
}

type Req struct {
	Op       string           `json:"op"`
	Level    string           `json:"level,omitempty"`
	Output   string           `json:"output,omitempty"`
	Access   string           `json:"access,omitempty"`
	First    bool             `json:"first,omitempty"`
	Pprof    int              `json:"pprof,omitempty"`
	Nodes    []*NodeRaw       `json:"nodes,omitempty"`
	Node     *NodeRaw         `json:"node,omitempty"`
	Tag      string           `json:"tag,omitempty"`
	Type     string           `json:"type,omitempty"`
	Users    []panel.UserInfo `json:"users,omitempty"`
	Added    []panel.UserInfo `json:"added,omitempty"`
	Deleted  []panel.UserInfo `json:"deleted,omitempty"`
	Modified []panel.UserInfo `json:"modified,omitempty"`
	Alive    map[int]int      `json:"alive,omitempty"`
	Min      int              `json:"min,omitempty"`
}

type Resp struct {
	Err     *string             `json:"err,omitempty"`
	Added   int                 `json:"added,omitempty"`
	Traffic []panel.UserTraffic `json:"traffic,omitempty"`
	Online  []panel.OnlineUser  `json:"online,omitempty"`
}

var (
	mu     sync.Mutex
	v2core *core.V2Core
)

func info(n *NodeRaw) *panel.NodeInfo {
	if n == nil {
		return nil
	}
	i, err := panel.BuildNodeInfo(n.Body, n.APIHost, n.NodeID)
	if err != nil {
		// The control plane only sends bodies the original decoded.
		log.Panicf("rebuild node info: %s", err)
	}
	i.DisableSniffing = n.DisableSniffing
	return i
}

func fail(err error) *Resp {
	if err == nil {
		return &Resp{}
	}
	s := err.Error()
	return &Resp{Err: &s}
}

func setLevel(level string) {
	switch level {
	case "debug":
		log.SetLevel(log.DebugLevel)
	case "info":
		log.SetLevel(log.InfoLevel)
	case "warn", "warning":
		log.SetLevel(log.WarnLevel)
	case "error":
		log.SetLevel(log.ErrorLevel)
	}
}

// logSetup is serverHandle's (First) or reload's logrus setup; the parent logs the open error.
func logSetup(r *Req) {
	if r.First {
		log.SetFormatter(&log.TextFormatter{
			DisableTimestamp: true,
			DisableQuote:     true,
			PadLevelText:     false,
		})
	}
	setLevel(r.Level)
	if r.Output == "" {
		return
	}
	f, err := os.OpenFile(r.Output, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0644)
	if r.First {
		log.SetOutput(f)
		return
	}
	if err == nil {
		if old, ok := log.StandardLogger().Out.(*os.File); ok && old != os.Stdout && old != os.Stderr {
			old.Close()
		}
		log.SetOutput(f)
	}
}

func call(r *Req) *Resp {
	switch r.Op {
	case "log":
		logSetup(r)
		if r.First {
			if r.Pprof != 0 {
				port := r.Pprof
				go func() {
					log.Infof("Starting pprof server on :%d", port)
					if err := http.ListenAndServe(fmt.Sprintf("127.0.0.1:%d", port), nil); err != nil {
						log.WithField("err", err).Error("pprof server failed")
					}
				}()
			}
			limiter.Init()
		}
		return &Resp{}
	case "core_start":
		infos := make([]*panel.NodeInfo, len(r.Nodes))
		for i, n := range r.Nodes {
			infos[i] = info(n)
		}
		c := conf.New()
		c.LogConfig = conf.LogConfig{Level: r.Level, Output: r.Output, Access: r.Access}
		nc := core.New(c)
		mu.Lock()
		v2core = nc
		mu.Unlock()
		return fail(nc.Start(infos))
	case "core_close":
		return fail(current().Close())
	case "close_exit":
		// serverHandle's `defer v2core.Close()` and the process exit right after it.
		_ = current().Close()
		os.Exit(0)
	case "add_node":
		return fail(current().AddNode(r.Tag, info(r.Node)))
	case "del_node":
		return fail(current().DelNode(r.Tag))
	case "add_users":
		added, err := current().AddUsers(&core.AddUsersParams{Tag: r.Tag, Users: r.Users, NodeInfo: info(r.Node)})
		res := fail(err)
		res.Added = added
		return res
	case "del_users":
		return fail(current().DelUsers(r.Users, r.Tag, info(r.Node)))
	case "traffic":
		t, err := current().GetUserTrafficSlice(r.Tag, r.Min)
		res := fail(err)
		res.Traffic = t
		return res
	case "limiter_add":
		limiter.AddLimiter(r.Type, r.Tag, r.Users, r.Alive)
		return &Resp{}
	case "limiter_del":
		limiter.DeleteLimiter(r.Tag)
		return &Resp{}
	case "limiter_alive":
		if l, err := limiter.GetLimiter(r.Tag); err == nil {
			l.AliveList = r.Alive
		}
		return &Resp{}
	case "limiter_update":
		if l, err := limiter.GetLimiter(r.Tag); err == nil {
			l.UpdateUser(r.Tag, r.Added, r.Deleted, r.Modified)
		}
		return &Resp{}
	case "online":
		l, err := limiter.GetLimiter(r.Tag)
		if err != nil {
			return fail(err)
		}
		o, err := l.GetOnlineDevice()
		res := fail(err)
		if o != nil {
			res.Online = *o
		}
		return res
	case "request_cert":
		return fail(node.RequestCert(info(r.Node)))
	case "renew_cert":
		node.RenewCert(info(r.Node), r.Tag)
		return &Resp{}
	}
	return fail(fmt.Errorf("unknown op %q", r.Op))
}

func current() *core.V2Core {
	mu.Lock()
	defer mu.Unlock()
	return v2core
}

type jsonCodec struct{}

func (jsonCodec) Marshal(v any) ([]byte, error)   { return json.Marshal(v) }
func (jsonCodec) Unmarshal(b []byte, v any) error { return json.Unmarshal(b, v) }
func (jsonCodec) Name() string                    { return "json" }

type service struct{}

var desc = grpc.ServiceDesc{
	ServiceName: "v2node.Core",
	HandlerType: (*any)(nil),
	Methods: []grpc.MethodDesc{{
		MethodName: "Call",
		Handler: func(_ any, _ context.Context, dec func(any) error, _ grpc.UnaryServerInterceptor) (any, error) {
			var r Req
			if err := dec(&r); err != nil {
				return nil, err
			}
			return call(&r), nil
		},
	}},
}

func main() {
	socket := flag.String("socket", "", "control socket path")
	flag.Parse()
	signal.Ignore(syscall.SIGINT, syscall.SIGTERM)
	_ = os.Remove(*socket)
	ln, err := net.Listen("unix", *socket)
	if err != nil {
		fmt.Fprintln(os.Stderr, "v2node-core:", err)
		os.Exit(1)
	}
	go func() {
		_, _ = io.Copy(io.Discard, os.Stdin)
		_ = os.Remove(*socket)
		os.Exit(0)
	}()
	s := grpc.NewServer(grpc.ForceServerCodec(jsonCodec{}))
	s.RegisterService(&desc, service{})
	_ = s.Serve(ln)
}
