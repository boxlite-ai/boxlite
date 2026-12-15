FROM debian:trixie-slim

RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends nfs-ganesha-vfs rpcbind \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /run/ganesha /export \
    && ln -sf /proc/self/mounts /etc/mtab

COPY ganesha.conf /etc/ganesha/ganesha.conf
# Fail startup on export errors instead of serving an empty NFS root.
CMD ["ganesha.nfsd", "-F", "-x", "-L", "STDERR", "-f", "/etc/ganesha/ganesha.conf"]
