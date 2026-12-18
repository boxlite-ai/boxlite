package main

import (
	"context"
	"encoding/binary"
	"io"
	"net"
	"net/netip"
	"sync"
)

const (
	maxIPv4DatagramPayload  = 65507
	maxSOCKS5DatagramHeader = 22
)

// Keep the IPv4 UDP packet within 65,507 bytes even with an IPv6 SOCKS5 target.
const maxProxyDatagram = maxIPv4DatagramPayload - maxSOCKS5DatagramHeader

func openSOCKS5Datagrams(ctx context.Context, control net.Conn, endpoint netip.Addr, target netip.AddrPort, credential *proxyCredentials, dial dialFunc) (net.Conn, error) {
	if err := negotiateSOCKS5Authentication(control, credential); err != nil {
		return nil, err
	}
	unspecified := netip.IPv4Unspecified()
	network := "udp4"
	if endpoint.Is6() {
		unspecified = netip.IPv6Unspecified()
		network = "udp6"
	}
	request := appendSOCKS5Address([]byte{5, 3, 0}, netip.AddrPortFrom(unspecified, 0))
	if n, err := control.Write(request); err != nil || n != len(request) {
		return nil, proxyHandshakeFailed
	}
	relay, err := readSOCKS5Reply(control)
	if err != nil {
		return nil, err
	}
	if !relay.IsValid() || relay.Port() == 0 || (!relay.Addr().IsUnspecified() && relay.Addr() != endpoint) {
		return nil, proxyHandshakeFailed
	}
	data, err := dial(ctx, network, netip.AddrPortFrom(endpoint, relay.Port()).String())
	if err != nil {
		if data != nil {
			_ = data.Close()
		}
		return nil, proxyUnreachable
	}
	return newSOCKS5DatagramConn(control, data, target), nil
}

func appendSOCKS5Address(packet []byte, target netip.AddrPort) []byte {
	address := target.Addr().Unmap()
	if address.Is4() {
		octets := address.As4()
		packet = append(packet, 1)
		packet = append(packet, octets[:]...)
	} else {
		octets := address.As16()
		packet = append(packet, 4)
		packet = append(packet, octets[:]...)
	}
	return binary.BigEndian.AppendUint16(packet, target.Port())
}

type socks5DatagramConn struct {
	net.Conn
	target    netip.AddrPort
	closeOnce func() error
	readMu    sync.Mutex
	readBuf   [maxProxyDatagram + maxSOCKS5DatagramHeader + 1]byte
}

func newSOCKS5DatagramConn(control, data net.Conn, target netip.AddrPort) *socks5DatagramConn {
	// RFC 1928 ties the UDP association to the TCP control connection.
	closeData := sync.OnceValue(data.Close)
	controlDone := make(chan struct{})
	go func() {
		defer close(controlDone)
		var extra [1]byte
		_, _ = control.Read(extra[:])
		_ = closeData()
	}()
	return &socks5DatagramConn{Conn: data, target: target, closeOnce: sync.OnceValue(func() error {
		controlErr := control.Close()
		dataErr := closeData()
		<-controlDone
		if controlErr != nil {
			return controlErr
		}
		return dataErr
	})}
}

func (c *socks5DatagramConn) Close() error { return c.closeOnce() }

func (c *socks5DatagramConn) Write(payload []byte) (int, error) {
	if len(payload) > maxProxyDatagram {
		return 0, io.ErrShortBuffer
	}
	packet := make([]byte, 3, maxSOCKS5DatagramHeader+len(payload))
	packet = appendSOCKS5Address(packet, c.target)
	packet = append(packet, payload...)
	if n, err := c.Conn.Write(packet); err != nil {
		return 0, err
	} else if n != len(packet) {
		return 0, io.ErrShortWrite
	}
	return len(payload), nil
}

func (c *socks5DatagramConn) Read(dst []byte) (int, error) {
	c.readMu.Lock()
	defer c.readMu.Unlock()
	for {
		n, err := c.Conn.Read(c.readBuf[:])
		if err != nil {
			return 0, err
		}
		packet := c.readBuf[:n]
		if len(packet) < 4 || packet[0] != 0 || packet[1] != 0 || packet[2] != 0 {
			continue
		}
		addressLength := 4
		switch packet[3] {
		case 1:
		case 4:
			addressLength = 16
		default:
			continue
		}
		end := 4 + addressLength
		if len(packet) < end+2 {
			continue
		}
		address, _ := netip.AddrFromSlice(packet[4:end])
		port := binary.BigEndian.Uint16(packet[end : end+2])
		payload := packet[end+2:]
		if netip.AddrPortFrom(address.Unmap(), port) != c.target || len(payload) > maxProxyDatagram {
			continue
		}
		if len(payload) > len(dst) {
			return 0, io.ErrShortBuffer
		}
		return copy(dst, payload), nil
	}
}
