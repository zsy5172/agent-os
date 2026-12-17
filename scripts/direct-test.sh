#!/bin/bash
set -euo pipefail
mkdir -p rootfs/workspace data rootfs/etc/systemd/system/multi-user.target.wants
cat >rootfs/etc/systemd/system/agent.service <<'UNIT'
[Unit]
Description=Probe daemon
[Service]
ExecStart=/bin/sh -c 'echo starting-probe; exec sleep infinity'
Restart=always
RestartSec=1
[Install]
WantedBy=multi-user.target
UNIT
ln -sf ../agent.service rootfs/etc/systemd/system/multi-user.target.wants/
gv() { ./runsc --root "$PWD/state" --network=none --platform=systrap --overlay2=none --in-sandbox-cgroup=v2 --net-raw=false "$@"; }
trap 'gv delete -force sandbox || true' EXIT
for extra in none SYS_ADMIN; do
  python3 - "$extra" <<'PY'
import json,sys,os
caps="CHOWN DAC_OVERRIDE FSETID FOWNER MKNOD NET_RAW SETGID SETUID SETFCAP SETPCAP NET_BIND_SERVICE SYS_CHROOT KILL AUDIT_WRITE".split()
if sys.argv[1]!="none":caps.append(sys.argv[1])
caps=['CAP_'+i for i in caps]
obj=dict(ociVersion="1.0.2",hostname="device",root=dict(path="rootfs",readonly=False),
 process=dict(terminal=False,user=dict(uid=0,gid=0),cwd="/",args=["/sbin/init"],env=["container=agent-os","PATH=/usr/sbin:/usr/bin:/sbin:/bin"],capabilities=dict(bounding=caps,effective=caps,permitted=caps)),
 linux=dict(namespaces=[dict(type=n) for n in "pid ipc uts mount network cgroup".split()],cgroupsPath="/agent-os/sandbox"),
 mounts=[dict(destination=d,type=t,source=t,options=opts.split()) for d,t,opts in [
 ("/proc","proc",""),("/dev","tmpfs","mode=755"),("/dev/pts","devpts","newinstance ptmxmode=0666"),("/dev/shm","tmpfs","mode=1777"),("/sys","sysfs","ro nosuid nodev noexec"),("/sys/fs/cgroup","cgroup","rw nosuid noexec nodev"),("/run","tmpfs","mode=755"),("/tmp","tmpfs","mode=1777")]]+[dict(destination="/workspace",type="bind",source=os.path.abspath("data"),options=["rbind","rw","nosuid","nodev"])])
json.dump(obj,open("config.json","w"))
PY
  echo "extra=$extra"
  gv run --detach --bundle "$PWD" sandbox
  sleep 5
  gv state sandbox
  if gv exec sandbox /bin/bash -ec '
    cat /proc/1/comm
    systemctl --failed --no-pager
    systemctl is-active agent
    systemd-run --unit=ordinary /bin/sleep infinity
    p=$(systemctl show -p MainPID --value agent)
    kill -KILL "$p"
    sleep 3
    systemctl is-active agent ordinary
    test "$p" != "$(systemctl show -p MainPID --value agent)"
    journalctl -u agent --no-pager | grep starting-probe
    systemctl poweroff --no-block
  '; then
    sleep 4
    gv state sandbox | grep stopped
    exit 0
  fi
  gv delete -force sandbox
done
exit 1
