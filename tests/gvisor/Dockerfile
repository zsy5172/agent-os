FROM debian:13-slim
ENV container=docker
RUN set -eu; export DEBIAN_FRONTEND=noninteractive; \
    apt-get update; apt-get install -y --no-install-recommends \
        systemd systemd-sysv dbus iptables busybox-static ca-certificates curl; \
    curl -fsSL https://download.docker.com/linux/debian/gpg -o /etc/apt/keyrings/docker.asc; \
    echo 'deb [signed-by=/etc/apt/keyrings/docker.asc] https://download.docker.com/linux/debian trixie stable' > /etc/apt/sources.list.d/docker.list; \
    apt-get update; apt-get install -y --no-install-recommends \
        docker-ce docker-ce-cli containerd.io docker-buildx-plugin; \
    mkdir -p /etc/docker; \
    echo '{"iptables":false,"ip6tables":false,"bridge":"none"}' > /etc/docker/daemon.json; \
    systemctl disable docker.service docker.socket containerd.service
STOPSIGNAL SIGRTMIN+3
CMD ["/sbin/init"]
