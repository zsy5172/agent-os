"""Generate two minimal OCI bundles in a fresh, disposable test directory."""
from pathlib import Path
import json, shutil, sys

for name in ("lab-a", "lab-b"):
    bundle = Path(name)
    root = bundle / "rootfs"
    (root / "bin").mkdir(parents=True)
    for path in ("workspace", "dev", "tmp", "proc", "sys"):
        (root / path).mkdir()
    shutil.copyfile(sys.argv[1], root / "bin/busybox")
    (root / "bin/busybox").chmod(0o755)
    for app in ["sh", "cat", "id", "sleep", "hostname"]:
        (root / "bin" / app).symlink_to("busybox")
    workspace = (bundle / "data").resolve()
    workspace.mkdir()
    mounts = [dict(destination="/" + path, type=kind, source=kind)
              for path, kind in [("proc", "proc"), ("dev", "tmpfs"), ("tmp", "tmpfs")]]
    mounts.append(dict(destination="/workspace", type="bind",
                       source=str(workspace), options=["rbind", "rw"]))
    config = dict(ociVersion="1.0.2", hostname=name,
                  root=dict(path="rootfs", readonly=True),
                  process=dict(user=dict(uid=0, gid=0), args=["/bin/sleep", "1800"],
                               env=["PATH=/bin"], cwd="/", terminal=False),
                  mounts=mounts,
                  linux=dict(namespaces=[dict(type=t) for t in ("pid","network","ipc","uts","mount")]))
    (bundle / "config.json").write_text(json.dumps(config) + "\n")
