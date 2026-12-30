"""Generate one private, offline ultra reader installation. No cluster access."""
import argparse
import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import tempfile

from infra.observability import reader
from release import ck


def provision(folder, source, instance, uids):
    ck.private_ip(source)
    if not re.fullmatch("[1-9][0-9]{0,19}", instance) or not uids or any(
            type(uid) is not int or not 0 < uid < 2**32-1 for uid in uids):
        raise ValueError("expected a management instance number and individual login UIDs")
    folder = folder.resolve()
    if any((d / ".git").exists() for d in (folder, *folder.parents)):
        raise ValueError("generate credentials outside any checkout")
    folder.mkdir(mode=0o700, exist_ok=False)
    password = secrets.token_hex(32)
    name = "ultra-ck-reader-" + secrets.token_hex(8)
    with tempfile.TemporaryDirectory(dir=folder) as tmp:
        def openssl(*args):
            subprocess.run(["openssl", *args], check=True, cwd=tmp, timeout=30,
                           stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)

        def read(key):
            return (Path(tmp) / key).read_text()

        openssl("req", "-new", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
                "-nodes", "-days", "100", "-subj", "/CN=ultra-ck",
                "-addext", "basicConstraints=critical,CA:TRUE,pathlen:0",
                "-addext", "keyUsage=critical,keyCertSign", "-keyout", "ca.key", "-out", "ca.crt")
        openssl("req", "-new", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
                "-nodes", "-subj", "/CN=" + ck.HOST, "-keyout", "tls.key", "-out", "tls.csr")
        (Path(tmp) / "extensions").write_text(
            f"subjectAltName=DNS:{ck.HOST}\nextendedKeyUsage=serverAuth\nbasicConstraints=CA:FALSE\n")
        openssl("x509", "-req", "-in", "tls.csr", "-CA", "ca.crt", "-CAkey", "ca.key",
                "-CAcreateserial", "-days", "90", "-extfile", "extensions", "-out", "tls.crt")
        openssl("verify", "-CAfile", "ca.crt", "-verify_hostname", ck.HOST, "tls.crt")
        secret = dict(kind="Secret", apiVersion="v1", immutable=True, type="Opaque",
                      metadata=dict(name=name, namespace="ultra"),
                      stringData={"server.xml": reader.SERVER, "users.xml": reader.users(password, source),
                                  "tls.crt": read("tls.crt"), "tls.key": read("tls.key")})
        settings = dict(uids=sorted(set(uids)), instance=instance, ip=None, ca=read("ca.crt"), password=password)
        for filename, data in (("secret.json", secret), ("manager.json", settings)):
            with os.fdopen(os.open(folder / filename, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "w") as f:
                json.dump(data, f)
    return name


if __name__ == "__main__":
    os.umask(0o077)
    parser = argparse.ArgumentParser()
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--source", required=True)
    parser.add_argument("--instance", required=True)
    parser.add_argument("--uid", required=True, type=int, action="append")
    args = parser.parse_args()
    print("Prepared private material for", provision(args.output, args.source, args.instance, args.uid))
