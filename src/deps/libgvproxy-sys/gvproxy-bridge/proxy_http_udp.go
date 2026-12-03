package main

import (
	"bufio"
	"encoding/binary"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/netip"
	"strconv"
	"strings"
	"sync"
)

const (
	datagramCapsuleType = 0
	maxDatagramCapsule  = maxIPv4DatagramPayload + 8 // Bound how much of a rejected capsule can be drained.
	connectUDPProtocol  = "connect-udp"
)

func openHTTPDatagrams(conn net.Conn, cfg proxyConnectorConfig, target netip.AddrPort) (net.Conn, error) {
	host := cfg.serverName
	if host == "" {
		host = cfg.endpoint.Addr().String()
	}
	authority := net.JoinHostPort(host, strconv.Itoa(int(cfg.endpoint.Port())))
	address := strings.ReplaceAll(target.Addr().String(), ":", "%3A")
	request := fmt.Sprintf("GET %s://%s/.well-known/masque/udp/%s/%d/ HTTP/1.1\r\nHost: %s\r\nConnection: Upgrade\r\nUpgrade: connect-udp\r\nCapsule-Protocol: ?1\r\n",
		cfg.scheme, authority, address, target.Port(), authority)
	request += proxyAuthorizationHeader(cfg.credential) + "\r\n"
	if n, err := io.WriteString(conn, request); err != nil || n != len(request) {
		return nil, proxyHandshakeFailed
	}
	headers := &io.LimitedReader{R: conn, N: proxyHeaderLimit}
	reader := bufio.NewReaderSize(headers, proxyHeaderLimit)
	response, err := http.ReadResponse(reader, &http.Request{Method: http.MethodGet})
	if err != nil {
		return nil, proxyHandshakeFailed
	}
	if response.StatusCode == http.StatusProxyAuthRequired {
		return nil, proxyAuthFailed
	}
	if response.ProtoMajor != 1 || response.ProtoMinor != 1 || response.StatusCode != http.StatusSwitchingProtocols ||
		!hasHTTPToken(response.Header.Values("Connection"), "Upgrade") ||
		!singleHTTPHeader(response.Header.Values("Upgrade"), connectUDPProtocol) ||
		!singleHTTPHeader(response.Header.Values("Capsule-Protocol"), "?1") {
		return nil, proxyHandshakeFailed
	}
	// The response parser may have read the start of the first capsule.
	headers.N = 0
	return &httpDatagramConn{Conn: conn, reader: io.MultiReader(reader, conn)}, nil
}

func hasHTTPToken(values []string, token string) bool {
	for _, value := range values {
		for field := range strings.SplitSeq(value, ",") {
			if strings.EqualFold(strings.TrimSpace(field), token) {
				return true
			}
		}
	}
	return false
}

func singleHTTPHeader(values []string, value string) bool {
	return len(values) == 1 && strings.EqualFold(strings.TrimSpace(values[0]), value)
}

type httpDatagramConn struct {
	net.Conn
	reader io.Reader
	readMu sync.Mutex
}

func (c *httpDatagramConn) Write(payload []byte) (int, error) {
	if len(payload) > maxProxyDatagram {
		return 0, io.ErrShortBuffer
	}
	packet := make([]byte, 1, len(payload)+6) // Type zero and up to four length bytes plus context zero.
	packet = appendCapsuleLength(packet, len(payload)+1)
	packet = append(packet, 0)
	packet = append(packet, payload...)
	if n, err := c.Conn.Write(packet); err != nil {
		return 0, err
	} else if n != len(packet) {
		return 0, io.ErrShortWrite
	}
	return len(payload), nil
}

func (c *httpDatagramConn) Read(dst []byte) (int, error) {
	c.readMu.Lock()
	defer c.readMu.Unlock()
	for {
		kind, err := readCapsuleVarint(c.reader)
		if err != nil {
			return 0, err
		}
		length, err := readCapsuleVarint(c.reader)
		if err != nil {
			return 0, err
		}
		if length > maxDatagramCapsule {
			return 0, proxyHandshakeFailed
		}
		capsule := &io.LimitedReader{R: c.reader, N: int64(length)}
		if kind == datagramCapsuleType {
			id, err := readCapsuleVarint(capsule)
			if err != nil {
				return 0, err
			}
			if id == 0 && capsule.N <= maxProxyDatagram && capsule.N <= int64(len(dst)) {
				return io.ReadFull(capsule, dst[:capsule.N])
			}
		}
		if _, err := io.CopyN(io.Discard, capsule, capsule.N); err != nil {
			return 0, err
		}
	}
}

func appendCapsuleLength(dst []byte, value int) []byte {
	switch {
	case value < 1<<6:
		return append(dst, byte(value))
	case value < 1<<14:
		return binary.BigEndian.AppendUint16(dst, uint16(value)|1<<14)
	default:
		return binary.BigEndian.AppendUint32(dst, uint32(value)|2<<30)
	}
}

func readCapsuleVarint(reader io.Reader) (uint64, error) {
	var encoded [8]byte
	if _, err := io.ReadFull(reader, encoded[:1]); err != nil {
		return 0, err
	}
	size := 1 << (encoded[0] >> 6)
	if _, err := io.ReadFull(reader, encoded[1:size]); err != nil {
		return 0, err
	}
	value := uint64(encoded[0] & 0x3f)
	for _, octet := range encoded[1:size] {
		value = value<<8 | uint64(octet)
	}
	return value, nil
}
