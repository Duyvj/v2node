// e2etool: helpers for the v2node-core-rs end-to-end tests.
//
//	e2etool ppshim  -listen 127.0.0.1:23051 -backend 127.0.0.1:20051 -src 198.51.100.10 -ver 2
//	e2etool tlsdest -listen 45.45.45.45:8443        (TLS 1.3 site used as REALITY target)
//	e2etool hold    -socks 127.0.0.1:22101 -target 45.45.45.45:19000   (prints "up", then "closed <unix-ms>")
package main

import (
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/binary"
	"flag"
	"fmt"
	"io"
	"math/big"
	"net"
	"os"
	"strconv"
	"time"
)

func header(ver int, src net.IP, sport int, dst net.IP, dport int) []byte {
	if ver == 1 {
		return []byte(fmt.Sprintf("PROXY TCP4 %s %s %d %d\r\n", src, dst, sport, dport))
	}
	h := []byte{0x0D, 0x0A, 0x0D, 0x0A, 0x00, 0x0D, 0x0A, 0x51, 0x55, 0x49, 0x54, 0x0A, 0x21, 0x11, 0, 12}
	h = append(h, src.To4()...)
	h = append(h, dst.To4()...)
	h = binary.BigEndian.AppendUint16(h, uint16(sport))
	h = binary.BigEndian.AppendUint16(h, uint16(dport))
	return h
}

func ppshim(listen, backend, src string, ver int) {
	ln, err := net.Listen("tcp", listen)
	if err != nil {
		panic(err)
	}
	srcIP := net.ParseIP(src)
	for {
		c, err := ln.Accept()
		if err != nil {
			continue
		}
		go func(c net.Conn) {
			defer c.Close()
			b, err := net.Dial("tcp", backend)
			if err != nil {
				return
			}
			defer b.Close()
			sport := c.RemoteAddr().(*net.TCPAddr).Port
			if _, err := b.Write(header(ver, srcIP, sport, net.ParseIP("203.0.113.1"), 443)); err != nil {
				return
			}
			done := make(chan struct{}, 2)
			go func() { io.Copy(b, c); b.(*net.TCPConn).CloseWrite(); done <- struct{}{} }()
			go func() { io.Copy(c, b); c.(*net.TCPConn).CloseWrite(); done <- struct{}{} }()
			<-done
			<-done
		}(c)
	}
}

func tlsdest(listen string) {
	key, _ := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	tpl := &x509.Certificate{
		SerialNumber: big.NewInt(1), Subject: pkix.Name{CommonName: "reality.test"},
		DNSNames: []string{"reality.test"}, NotBefore: time.Now().Add(-time.Hour), NotAfter: time.Now().Add(24 * 365 * time.Hour),
	}
	der, _ := x509.CreateCertificate(rand.Reader, tpl, tpl, &key.PublicKey, key)
	cfg := &tls.Config{MinVersion: tls.VersionTLS13, Certificates: []tls.Certificate{{Certificate: [][]byte{der}, PrivateKey: key}}}
	ln, err := tls.Listen("tcp", listen, cfg)
	if err != nil {
		panic(err)
	}
	for {
		c, err := ln.Accept()
		if err != nil {
			continue
		}
		go func(c net.Conn) {
			defer c.Close()
			c.SetDeadline(time.Now().Add(10 * time.Second))
			buf := make([]byte, 4096)
			if _, err := c.Read(buf); err == nil {
				c.Write([]byte("HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\ndest\n"))
			}
		}(c)
	}
}

func hold(socks, tgt string) {
	c, err := net.DialTimeout("tcp", socks, 10*time.Second)
	if err != nil {
		fmt.Println("fail dial", err)
		return
	}
	c.SetDeadline(time.Now().Add(20 * time.Second))
	c.Write([]byte{5, 1, 0})
	b := make([]byte, 2)
	if _, err = io.ReadFull(c, b); err != nil {
		fmt.Println("fail auth", err)
		return
	}
	host, ps, _ := net.SplitHostPort(tgt)
	port, _ := strconv.Atoi(ps)
	req := append([]byte{5, 1, 0, 1}, net.ParseIP(host).To4()...)
	req = binary.BigEndian.AppendUint16(req, uint16(port))
	c.Write(req)
	rep := make([]byte, 10)
	if _, err = io.ReadFull(c, rep); err != nil || rep[1] != 0 {
		fmt.Println("fail connect", rep, err)
		return
	}
	c.Write([]byte("H 16\n"))
	if _, err := io.CopyN(io.Discard, c, 16); err != nil {
		fmt.Println("fail data", err)
		return
	}
	c.SetDeadline(time.Time{})
	fmt.Println("up", time.Now().UnixMilli())
	io.Copy(io.Discard, c)
	fmt.Println("closed", time.Now().UnixMilli())
}

func main() {
	fs := flag.NewFlagSet(os.Args[1], flag.ExitOnError)
	listen := fs.String("listen", "", "")
	backend := fs.String("backend", "", "")
	src := fs.String("src", "198.51.100.10", "")
	ver := fs.Int("ver", 2, "")
	socks := fs.String("socks", "", "")
	tgt := fs.String("target", "45.45.45.45:19000", "")
	fs.Parse(os.Args[2:])
	switch os.Args[1] {
	case "ppshim":
		ppshim(*listen, *backend, *src, *ver)
	case "tlsdest":
		tlsdest(*listen)
	case "hold":
		hold(*socks, *tgt)
	}
}
