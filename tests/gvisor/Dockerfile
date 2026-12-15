FROM debian:13-slim
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    systemd systemd-sysv dbus docker.io docker-cli busybox-static iptables && \
    mkdir -p /etc/docker && \
    echo '{"iptables":false,"ip6tables":false,"bridge":"none","storage-driver":"vfs","exec-opts":["native.cgroupdriver=cgroupfs"]}' > /etc/docker/daemon.json && \
    systemctl disable docker.service docker.socket containerd.service
ENV container=docker
STOPSIGNAL SIGRTMIN+3
CMD ["/sbin/init"]
