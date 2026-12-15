FROM docker:29.9.3-dind AS engine
RUN mkdir /export && for cmd in runc dockerd docker containerd containerd-shim-runc-v2; do cp -L "$(command -v "$cmd")" /export/; done
FROM debian:13-slim
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    systemd systemd-sysv dbus docker.io docker-cli busybox-static iptables && \
    mkdir -p /etc/docker && \
    echo '{"iptables":false,"ip6tables":false,"bridge":"none"}' > /etc/docker/daemon.json && \
    systemctl disable docker.service docker.socket containerd.service
ENV container=docker
STOPSIGNAL SIGRTMIN+3
CMD ["/sbin/init"]
COPY --from=engine /export/runc /usr/sbin/runc
COPY --from=engine /export/dockerd /usr/sbin/dockerd
COPY --from=engine /export/docker /usr/bin/docker
COPY --from=engine /export/containerd /export/containerd-shim-runc-v2 /usr/bin/
