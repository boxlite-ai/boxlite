package main

import (
	"encoding/binary"
	"io"
	"net/netip"
)

func connectSOCKS5(conn io.ReadWriter, target netip.AddrPort, credential *proxyCredentials) error {
	if err := negotiateSOCKS5Authentication(conn, credential); err != nil {
		return err
	}
	ip := target.Addr().As4()
	request := [10]byte{5, 1, 0, 1, ip[0], ip[1], ip[2], ip[3]}
	binary.BigEndian.PutUint16(request[8:], target.Port())
	if _, err := conn.Write(request[:]); err != nil {
		return proxyHandshakeFailed
	}
	_, err := readSOCKS5Reply(conn)
	return err
}

func negotiateSOCKS5Authentication(conn io.ReadWriter, credential *proxyCredentials) error {
	method := byte(0)
	if credential != nil {
		method = 2
	}
	var selection [2]byte
	if _, err := conn.Write([]byte{5, 1, method}); err != nil {
		return proxyHandshakeFailed
	}
	if _, err := io.ReadFull(conn, selection[:]); err != nil || selection[0] != 5 {
		return proxyHandshakeFailed
	}
	if selection[1] != method {
		return proxyAuthFailed
	}
	if credential != nil {
		return authenticateSOCKS5(conn, *credential)
	}
	return nil
}

func authenticateSOCKS5(conn io.ReadWriter, credential proxyCredentials) error {
	request := []byte{1, byte(len(credential.username))}
	request = append(request, credential.username...)
	request = append(request, byte(len(credential.password)))
	request = append(request, credential.password...)
	if _, err := conn.Write(request); err != nil {
		return proxyHandshakeFailed
	}
	var response [2]byte
	if _, err := io.ReadFull(conn, response[:]); err != nil || response[0] != 1 {
		return proxyHandshakeFailed
	}
	if response[1] != 0 {
		return proxyAuthFailed
	}
	return nil
}

func readSOCKS5Reply(conn io.Reader) (netip.AddrPort, error) {
	var header [4]byte
	if _, err := io.ReadFull(conn, header[:]); err != nil || header[0] != 5 || header[2] != 0 {
		return netip.AddrPort{}, proxyHandshakeFailed
	}
	var address netip.Addr
	var raw [16]byte
	switch header[3] {
	case 1:
		if _, err := io.ReadFull(conn, raw[:4]); err != nil {
			return netip.AddrPort{}, proxyHandshakeFailed
		}
		address = netip.AddrFrom4([4]byte(raw[:4]))
	case 4:
		if _, err := io.ReadFull(conn, raw[:]); err != nil {
			return netip.AddrPort{}, proxyHandshakeFailed
		}
		address = netip.AddrFrom16(raw).Unmap()
	case 3:
		var size [1]byte
		if _, err := io.ReadFull(conn, size[:]); err != nil || size[0] == 0 {
			return netip.AddrPort{}, proxyHandshakeFailed
		}
		if _, err := io.CopyN(io.Discard, conn, int64(size[0])); err != nil {
			return netip.AddrPort{}, proxyHandshakeFailed
		}
	default:
		return netip.AddrPort{}, proxyHandshakeFailed
	}
	var port [2]byte
	if _, err := io.ReadFull(conn, port[:]); err != nil {
		return netip.AddrPort{}, proxyHandshakeFailed
	}
	switch header[1] {
	case 0:
		return netip.AddrPortFrom(address, binary.BigEndian.Uint16(port[:])), nil
	case 4, 5: // Host unreachable or connection refused for this destination.
		return netip.AddrPort{}, errProxyRemoteCandidate
	default:
		return netip.AddrPort{}, proxyHandshakeFailed
	}
}
