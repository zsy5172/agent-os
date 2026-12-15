#!/bin/bash
# Inside an offline, disposable gVisor sandbox. No host Docker socket.
set -eu
test "$(cat /proc/1/comm)" = systemd
systemctl --version | head -1
runc --version | head -1
systemctl start docker
systemctl is-active docker
docker version --format 'inner docker {{.Server.Version}}'
docker info --format "cgroup={{.CgroupDriver}} storage={{.Driver}}"
mkdir /tmp/build
cd /tmp/build
cp /bin/busybox .
chmod 755 busybox
printf 'FROM scratch\nCOPY busybox /busybox\nRUN ["/busybox","echo","build-step"]\nENTRYPOINT ["/busybox"]\n' > Dockerfile
if ! docker build --network=none -t local-probe .; then
  echo "Build failed, testing import separately"
  tar -cf - busybox | docker import --change 'ENTRYPOINT ["/busybox"]' - local-probe
  build_failed=1
fi
test "$(docker run --rm --network=none local-probe echo nested-ok)" = nested-ok
echo "PASS systemd, dockerd and offline nested container"
docker run --network=none --name inner -d local-probe sleep 300
docker pause inner
test "$(docker inspect --format '{{.State.Paused}}' inner)" = true
docker unpause inner
docker exec inner /busybox echo exec-ok
docker rm -f inner
echo "PASS inner pause/unpause and exec"
test "${build_failed:-0}" = 0
