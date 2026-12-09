// confdump records what the original's conf.LoadFromPath makes of each config file in a corpus.
// Usage (from the repo root, Linux): go run ./rust/tools/confdump <spec.jsonl> <workdir> <out.jsonl>
// spec lines: {"name": "a.json", "text": "..."} or {"name": "d.json", "dir": true}.
// Each file is loaded 20 times; when the results differ, all distinct results are kept.
package main

import (
	"bufio"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"

	"github.com/wyx2685/v2node/conf"
)

type spec struct {
	Name string `json:"name"`
	Text string `json:"text"`
	Dir  bool   `json:"dir"`
}

type result struct {
	Err  *string    `json:"err,omitempty"`
	Conf *conf.Conf `json:"conf,omitempty"`
}

type line struct {
	Name    string   `json:"name"`
	Results []result `json:"results"`
}

func main() {
	if len(os.Args) != 4 {
		fmt.Fprintln(os.Stderr, "usage: confdump <spec.jsonl> <workdir> <out.jsonl>")
		os.Exit(2)
	}
	in, err := os.Open(os.Args[1])
	if err != nil {
		panic(err)
	}
	work := os.Args[2]
	if err := os.RemoveAll(work); err != nil {
		panic(err)
	}
	if err := os.MkdirAll(work, 0o755); err != nil {
		panic(err)
	}
	var specs []spec
	sc := bufio.NewScanner(in)
	sc.Buffer(make([]byte, 1<<20), 1<<20)
	for sc.Scan() {
		if len(sc.Bytes()) == 0 {
			continue
		}
		var s spec
		if err := json.Unmarshal(sc.Bytes(), &s); err != nil {
			panic(fmt.Sprintf("%s: %v", sc.Text(), err))
		}
		p := filepath.Join(work, s.Name)
		if s.Dir {
			if err := os.MkdirAll(p, 0o755); err != nil {
				panic(err)
			}
		} else if err := os.WriteFile(p, []byte(s.Text), 0o644); err != nil {
			panic(err)
		}
		specs = append(specs, s)
	}
	out, err := os.Create(os.Args[3])
	if err != nil {
		panic(err)
	}
	defer out.Close()
	enc := json.NewEncoder(out)
	for _, s := range specs {
		l := line{Name: s.Name}
		seen := map[string]bool{}
		for range 20 {
			c := conf.New()
			var r result
			if err := c.LoadFromPath(work + "/" + s.Name); err != nil {
				msg := strings.ReplaceAll(err.Error(), work+"/", "@W/")
				r.Err = &msg
			} else {
				r.Conf = c
			}
			key, _ := json.Marshal(r)
			if !seen[string(key)] {
				seen[string(key)] = true
				l.Results = append(l.Results, r)
			}
		}
		if err := enc.Encode(l); err != nil {
			panic(err)
		}
	}
}
