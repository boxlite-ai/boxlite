FROM debian:trixie-slim

# Ganesha 6.5 incorrectly returns OP_ILLEGAL for GET_DIR_DELEGATION.
# Linux needs NOTSUPP to fall back to regular directory access (upstream #1385).
RUN echo 'deb http://deb.debian.org/debian trixie-backports main' > /etc/apt/sources.list.d/backports.list \
    && apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends nfs-ganesha-vfs/trixie-backports rpcbind \
    && dpkg --compare-versions "$(dpkg-query -W -f='${Version}' nfs-ganesha)" ge 9.14 \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /run/ganesha /export \
    && ln -sf /proc/self/mounts /etc/mtab

COPY ganesha.conf /etc/ganesha/ganesha.conf
# Fail startup on export errors instead of serving an empty NFS root.
CMD ["ganesha.nfsd", "-F", "-x", "-L", "STDERR", "-f", "/etc/ganesha/ganesha.conf"]
