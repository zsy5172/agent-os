FROM docker:28.5.2-dind AS engine
FROM debian:13-slim
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    systemd systemd-sysv dbus docker.io docker-cli busybox-static iptables && \
    mkdir -p /etc/docker && \
    echo '{"iptables":false,"ip6tables":false,"bridge":"none","storage-driver":"vfs"}' > /etc/docker/daemon.json && \
    systemctl disable docker.service docker.socket containerd.service
ENV container=docker
STOPSIGNAL SIGRTMIN+3
CMD ["/sbin/init"]
COPY --from=engine /usr/local/bin/runc /usr/sbin/runc
COPY --from=engine /usr/local/bin/dockerd /usr/sbin/dockerd
COPY --from=engine /usr/local/bin/docker /usr/bin/docker
COPY --from=engine /usr/local/bin/containerd /usr/local/bin/containerd-shim-runc-v2 /usr/bin/
