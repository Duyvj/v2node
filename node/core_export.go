package node

import (
	panel "github.com/wyx2685/v2node/api/v2board"
)

// RequestCert runs Controller.requestCert for v2node-core.
func RequestCert(info *panel.NodeInfo) error {
	c := &Controller{info: info}
	return c.requestCert()
}

// RenewCert runs Controller.renewCertTask for v2node-core.
func RenewCert(info *panel.NodeInfo, tag string) {
	c := &Controller{info: info, tag: tag}
	_ = c.renewCertTask(nil)
}
