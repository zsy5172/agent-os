//! 基础系统归档与实例系统目录（06）。解包保留权限和属主，不写出目标目录之外；
//! 写入宿主生成的文件时不跟随系统目录里的符号链接。

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::util::random_token;

/// 找到基础系统归档：`<名称>.tar.zst` 或 `<名称>.tar`。
pub fn archive_path(images_dir: &Path, name: &str) -> Result<PathBuf> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        || name.starts_with('.')
    {
        bail!("基础系统名称无效：{name}");
    }
    for ext in ["tar.zst", "tar"] {
        let p = images_dir.join(format!("{name}.{ext}"));
        if p.is_file() {
            return Ok(p);
        }
    }
    bail!("找不到基础系统 {name} 的归档（{}）", images_dir.display())
}

fn open_archive(archive: &Path) -> Result<tar::Archive<Box<dyn Read>>> {
    let f = fs::File::open(archive).with_context(|| format!("打开 {}", archive.display()))?;
    let reader: Box<dyn Read> = if archive.extension().is_some_and(|e| e == "zst") {
        Box::new(zstd::stream::read::Decoder::new(f)?)
    } else {
        Box::new(f)
    };
    Ok(tar::Archive::new(reader))
}

/// 从镜像内的实际可执行文件识别架构，不依赖归档名称。
pub fn check_arch(archive: &Path) -> Result<()> {
    use std::collections::HashMap;
    use std::os::unix::fs::MetadataExt;
    use std::sync::{LazyLock, Mutex};

    // 每分钟检查一次。仅在归档变更后才重新解压扫描，扫描时不持锁。
    type Stamp = (u64, u64, i64, i64);
    static VERIFIED: LazyLock<Mutex<HashMap<PathBuf, Stamp>>> = LazyLock::new(Default::default);
    let m = fs::metadata(archive)?;
    let stamp = (m.dev(), m.ino(), m.ctime(), m.ctime_nsec());
    if VERIFIED.lock().unwrap().get(archive) == Some(&stamp) {
        return Ok(());
    }
    let mut ar = open_archive(archive)?;
    for entry in ar.entries()? {
        let mut entry = entry?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path()?;
        let path = path.strip_prefix(".").unwrap_or(&path);
        if !matches!(
            path.to_str(),
            Some("bin/bash" | "usr/bin/bash" | "usr/lib/systemd/systemd" | "lib/systemd/systemd")
        ) {
            continue;
        }
        check_elf(&mut entry)?;
        VERIFIED.lock().unwrap().insert(archive.into(), stamp);
        return Ok(());
    }
    bail!("基础系统中找不到 bash 或 systemd")
}

pub(crate) fn check_elf(mut reader: impl Read) -> Result<()> {
    let mut h = [0; 20];
    reader.read_exact(&mut h)?;
    if &h[..6] != b"\x7fELF\x02\x01" {
        bail!("可执行文件不是 64 位小端 ELF");
    }
    let arch = match u16::from_le_bytes([h[18], h[19]]) {
        62 => "x86_64",
        183 => "arm64",
        n => bail!("不支持的 ELF 架构 {n}"),
    };
    if arch != crate::node::arch() {
        bail!("程序架构 {arch} 与节点 {} 不匹配", crate::node::arch());
    }
    Ok(())
}

fn unpack(archive: &Path, dest: &Path) -> Result<()> {
    let mut ar = open_archive(archive)?;
    ar.set_preserve_permissions(true);
    ar.set_preserve_ownerships(true);
    ar.set_unpack_xattrs(false);
    ar.set_overwrite(true);
    // `unpack` 拒绝含 `..` 或绝对路径的条目，并且不经由已解出的符号链接写到目标之外。
    ar.unpack(dest)
        .with_context(|| format!("解包 {}", archive.display()))?;
    Ok(())
}

/// 系统目录标识的文件名，放在实例目录里、沙箱挂载范围之外（14）。
pub const MARKER: &str = "system.id";

/// 系统目录标识：当前系统目录由哪个目标代次的重建产生，以及用的归档。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Marker {
    pub epoch: i64,
    pub digest: String,
    pub base_system: String,
}

/// 读系统目录标识。没有或读不出时返回 `None`（旧实例按代次 0 处理）。
pub fn read_marker(inst_dir: &Path) -> Option<Marker> {
    let text = fs::read_to_string(inst_dir.join(MARKER)).ok()?;
    serde_json::from_str(&text).ok()
}

/// 写系统目录标识：同目录临时文件、刷盘、原子改名，再刷盘目录。
pub fn write_marker(inst_dir: &Path, m: &Marker) -> Result<()> {
    let tmp = inst_dir.join(format!(".{MARKER}.{}", random_token(6)));
    {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(&tmp)
            .with_context(|| format!("写 {}", tmp.display()))?;
        f.write_all(serde_json::to_string(m)?.as_bytes())?;
        f.sync_all()?;
    }
    if let Err(e) = fs::rename(&tmp, inst_dir.join(MARKER)) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    sync_dir(inst_dir)
}

fn sync_dir(dir: &Path) -> Result<()> {
    fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .with_context(|| format!("刷盘 {}", dir.display()))
}

/// 实例目录里现存 bundle 的沙箱 ID 和代次。
pub fn bundles(inst_dir: &Path) -> Vec<(i64, String)> {
    let mut v = Vec::new();
    if let Ok(it) = fs::read_dir(inst_dir.join("bundles")) {
        for d in it.flatten() {
            let Some(name) = d.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if let Some(e) = name
                .rsplit_once("-e")
                .and_then(|(_, n)| n.parse::<i64>().ok())
            {
                v.push((e, name));
            }
        }
    }
    v.sort();
    v
}

/// 本机现场留下的最高代次：系统目录标识与实例目录里现存 bundle（`aos-<ID>-e<代次>`）
/// 的代次取较大值。数据库从备份恢复后用来发现比记录新的现场（14、18）。
pub fn on_disk_epoch(inst_dir: &Path) -> i64 {
    let m = read_marker(inst_dir).map_or(0, |m| m.epoch);
    bundles(inst_dir).last().map_or(m, |(e, _)| m.max(*e))
}

/// 归档内容的 SHA-256（十六进制）。
pub fn archive_digest(archive: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut f = fs::File::open(archive).with_context(|| format!("打开 {}", archive.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

/// 为目标代次准备系统目录（14 的“重建中断后如何判断进度”）：标识已是目标代次时不再
/// 解包；否则从归档重建并写标识。返回是否解包了。
pub fn prepare(
    images_dir: &Path,
    name: &str,
    inst_dir: &Path,
    system: &Path,
    epoch: i64,
) -> Result<bool> {
    if read_marker(inst_dir).is_some_and(|m| m.epoch == epoch) && !missing(system) {
        return Ok(false);
    }
    let archive = archive_path(images_dir, name)?;
    check_arch(&archive)?;
    let digest = archive_digest(&archive)?;
    install(images_dir, name, system)?;
    write_marker(
        inst_dir,
        &Marker {
            epoch,
            digest,
            base_system: name.to_string(),
        },
    )?;
    Ok(true)
}

/// 从归档重建系统目录：先解包到同级临时目录，再替换。旧目录改名后删除。
pub fn install(images_dir: &Path, name: &str, system: &Path) -> Result<()> {
    let archive = archive_path(images_dir, name)?;
    let parent = system.parent().context("系统目录没有上级目录")?;
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".system-new-{}", random_token(8)));
    fs::create_dir(&tmp)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
    if let Err(e) = unpack(&archive, &tmp) {
        let _ = crate::safefs::remove_tree(&tmp);
        return Err(e);
    }
    if fs::symlink_metadata(system).is_ok() {
        let old = parent.join(format!(".system-old-{}", random_token(8)));
        fs::rename(system, &old)?;
        fs::rename(&tmp, system)?;
        sync_dir(parent)?;
        if let Err(e) = crate::safefs::remove_tree(&old) {
            tracing::warn!("旧系统目录没有删干净：{e:#}");
        }
    } else {
        fs::rename(&tmp, system)?;
        sync_dir(parent)?;
    }
    Ok(())
}

/// 虚拟机的系统盘，相对实例目录（25）。
pub const DISK_IMAGE: &str = "disk/system.img";

/// 不重建就启动时核对系统的格式。实例目录里只有另一种格式的系统，说明换了运行方式却没有
/// 重建成功，或恢复了另一种运行方式的备份，不能当成还没有系统而从归档新建。
pub fn check_format(inst_dir: &Path, vm: bool) -> Result<()> {
    let image = inst_dir.join(DISK_IMAGE).exists();
    let dir = !missing(&inst_dir.join("system"));
    match (vm, image, dir) {
        (true, false, true) => bail!(
            "实例目录里只有容器用的系统目录，没有虚拟机的系统盘。请重建系统，或先恢复虚拟机的备份"
        ),
        (false, true, false) => {
            bail!("实例目录里只有虚拟机的系统盘，没有系统目录。请重建系统，或把运行方式改回虚拟机")
        }
        _ => Ok(()),
    }
}

/// 系统目录是否需要从归档建立。
pub fn missing(system: &Path) -> bool {
    match fs::read_dir(system) {
        Ok(mut it) => it.next().is_none(),
        Err(_) => true,
    }
}

/// 启动前核对：路径存在、是目录（不是符号链接）、属于运行服务的用户。
pub fn check_dir(path: &Path, what: &str) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let m =
        fs::symlink_metadata(path).with_context(|| format!("{what} {} 不存在", path.display()))?;
    if !m.is_dir() {
        bail!("{what} {} 不是目录", path.display());
    }
    if m.uid() != rustix::process::geteuid().as_raw() {
        bail!("{what} {} 的属主不对", path.display());
    }
    Ok(())
}

/// 在系统目录的 `etc` 下写一个宿主生成的文件。`etc` 必须是真实目录；目标若是
/// 符号链接或其他非普通文件，先删除再新建，不会写到系统目录之外。
fn write_etc(system: &Path, name: &str, content: &str) -> Result<()> {
    let etc = system.join("etc");
    match fs::symlink_metadata(&etc) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => bail!("系统目录的 /etc 不是目录"),
        Err(_) => fs::create_dir(&etc)?,
    }
    let path = etc.join(name);
    if let Ok(m) = fs::symlink_metadata(&path) {
        if m.is_dir() {
            bail!("/etc/{name} 是目录");
        }
        fs::remove_file(&path)?;
    }
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(&path)?;
    // 新建时的权限受服务的 umask 影响，实例里的普通用户（例如 apt 的 _apt）也要能读。
    f.set_permissions(fs::Permissions::from_mode(0o644))?;
    f.write_all(content.as_bytes())?;
    Ok(())
}

/// 宿主的名称服务器在哪里找。用 systemd-resolved 或 NetworkManager 自带缓存的机器，
/// `/etc/resolv.conf` 里只有本机的回环地址，真正的服务器写在后面两个文件里。
const RESOLV: [&str; 3] = [
    "/etc/resolv.conf",
    "/run/systemd/resolve/resolv.conf",
    "/run/NetworkManager/no-stub-resolv.conf",
];

/// 实例的 `/etc/resolv.conf`：宿主使用的名称服务器。实例连不上宿主的回环地址，实例网络也
/// 只有 IPv4，所以只取第一个有其他 IPv4 地址的文件。都没有时为空。
pub fn resolv_conf() -> String {
    let text = RESOLV
        .iter()
        .map(|p| nameservers(&fs::read_to_string(p).unwrap_or_default()))
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    if text.is_empty() {
        tracing::warn!(
            "宿主没有实例能用的 DNS 服务器（{} 里只有回环地址或没有内容），实例解析不了域名",
            RESOLV[0]
        );
    }
    text
}

/// glibc 只用前三个。
fn nameservers(text: &str) -> String {
    text.lines()
        .filter_map(|l| l.trim().strip_prefix("nameserver"))
        .filter_map(|a| a.trim().parse::<std::net::Ipv4Addr>().ok())
        .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
        .take(3)
        .map(|ip| format!("nameserver {ip}\n"))
        .collect()
}

/// 每次启动前写 DNS 与主机名。虚拟机只在建系统盘时写，之后见 `vm::cmdline`。
pub fn prepare_etc(system: &Path) -> Result<()> {
    write_etc(system, "resolv.conf", &resolv_conf())?;
    write_etc(system, "hostname", "device\n")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_nameservers_reachable_from_instances_are_used() {
        let stub = "# comment\nnameserver 127.0.0.53\noptions edns0 trust-ad\nsearch .\n";
        assert_eq!(nameservers(stub), "");
        assert_eq!(
            nameservers("nameserver fe80::1%eth0\nnameserver\t10.0.0.1\n nameserver 10.0.0.2 \n"),
            "nameserver 10.0.0.1\nnameserver 10.0.0.2\n"
        );
        let many = "nameserver 10.0.0.1\n".repeat(5);
        assert_eq!(nameservers(&many).lines().count(), 3);
    }

    #[test]
    fn etc_symlink_is_replaced_not_followed() {
        let d = std::env::temp_dir().join(format!("aos-rootfs-{}", random_token(6)));
        let sys = d.join("system");
        fs::create_dir_all(sys.join("etc")).unwrap();
        let outside = d.join("outside");
        fs::write(&outside, "keep").unwrap();
        std::os::unix::fs::symlink(&outside, sys.join("etc/resolv.conf")).unwrap();
        prepare_etc(&sys).unwrap();
        assert_eq!(fs::read_to_string(&outside).unwrap(), "keep");
        assert!(
            fs::symlink_metadata(sys.join("etc/resolv.conf"))
                .unwrap()
                .is_file()
        );
        assert_eq!(
            fs::read_to_string(sys.join("etc/hostname")).unwrap(),
            "device\n"
        );
        assert!(archive_path(&d, "../x").is_err());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_system_in_the_other_format_is_not_ignored() {
        let d = tempfile::tempdir().unwrap();
        let ok = |vm| check_format(d.path(), vm).is_ok();
        assert!(ok(true) && ok(false), "还没有系统时照常新建");
        fs::create_dir_all(d.path().join("system/etc")).unwrap();
        assert!(!ok(true) && ok(false));
        fs::create_dir_all(d.path().join("disk")).unwrap();
        fs::write(d.path().join(DISK_IMAGE), "").unwrap();
        assert!(ok(true) && ok(false));
        fs::remove_dir_all(d.path().join("system")).unwrap();
        assert!(ok(true) && !ok(false));
    }

    #[test]
    fn changed_architecture_rejected_before_reset() {
        let d = tempfile::tempdir().unwrap();
        let archive = d.path().join("base.tar");
        let mut elf = fs::read("/bin/bash").unwrap();
        let write = |elf: &[u8]| {
            let mut b = tar::Builder::new(fs::File::create(&archive).unwrap());
            let mut h = tar::Header::new_gnu();
            h.set_size(20);
            b.append_data(&mut h, "./usr/bin/bash", &elf[..20]).unwrap();
            b.finish().unwrap();
        };
        write(&elf);
        check_arch(&archive).unwrap();
        elf[18] = if elf[18] == 62 { 183 } else { 62 };
        fs::rename(&archive, d.path().join("old.tar")).unwrap();
        write(&elf);
        let sys = d.path().join("system");
        assert!(
            prepare(d.path(), "base", d.path(), &sys, 2)
                .unwrap_err()
                .to_string()
                .contains("不匹配")
        );
        assert!(!sys.exists());
    }

    #[test]
    fn install_from_tar() {
        let d = std::env::temp_dir().join(format!("aos-rootfs-{}", random_token(6)));
        let images = d.join("images");
        fs::create_dir_all(&images).unwrap();
        {
            let f = fs::File::create(images.join("mini.tar")).unwrap();
            let mut b = tar::Builder::new(f);
            let mut h = tar::Header::new_gnu();
            h.set_size(3);
            h.set_mode(0o644);
            // 解包保留属主；用当前用户，非 root 运行测试（如 CI）时也能设置。
            h.set_uid(rustix::process::geteuid().as_raw().into());
            h.set_gid(rustix::process::getegid().as_raw().into());
            h.set_mtime(0);
            h.set_cksum();
            b.append_data(&mut h, "etc/os-release", &b"x=1"[..])
                .unwrap();
            b.finish().unwrap();
        }
        let sys = d.join("inst/system");
        install(&images, "mini", &sys).unwrap();
        assert_eq!(
            fs::read_to_string(sys.join("etc/os-release")).unwrap(),
            "x=1"
        );
        install(&images, "mini", &sys).unwrap();
        assert!(!missing(&sys));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn prepare_writes_marker_and_skips_the_same_epoch() {
        let d = tempfile::tempdir().unwrap();
        let images = d.path().join("images");
        fs::create_dir_all(&images).unwrap();
        {
            let f = fs::File::create(images.join("mini.tar")).unwrap();
            let mut b = tar::Builder::new(f);
            let mut h = tar::Header::new_gnu();
            h.set_size(3);
            h.set_mode(0o644);
            h.set_uid(rustix::process::geteuid().as_raw().into());
            h.set_gid(rustix::process::getegid().as_raw().into());
            h.set_mtime(0);
            h.set_cksum();
            b.append_data(&mut h, "etc/os-release", &b"x=1"[..])
                .unwrap();
            let elf = &fs::read("/bin/bash").unwrap()[..20];
            h.set_size(20);
            b.append_data(&mut h, "usr/bin/bash", elf).unwrap();
            b.finish().unwrap();
        }
        let inst = d.path().join("inst");
        fs::create_dir_all(inst.join("bundles/aos-i-e7")).unwrap();
        let sys = inst.join("system");
        assert_eq!(on_disk_epoch(&inst), 7);
        assert!(read_marker(&inst).is_none());
        assert!(prepare(&images, "mini", &inst, &sys, 9).unwrap());
        let m = read_marker(&inst).unwrap();
        assert_eq!(m.epoch, 9);
        assert_eq!(m.base_system, "mini");
        assert_eq!(m.digest, archive_digest(&images.join("mini.tar")).unwrap());
        assert_eq!(on_disk_epoch(&inst), 9);
        // 同一目标代次（重建中断后继续）：不再解包，系统里的改动保留。
        fs::write(sys.join("etc/os-release"), "changed").unwrap();
        assert!(!prepare(&images, "mini", &inst, &sys, 9).unwrap());
        assert_eq!(
            fs::read_to_string(sys.join("etc/os-release")).unwrap(),
            "changed"
        );
        // 新的目标代次：重新解包。
        assert!(prepare(&images, "mini", &inst, &sys, 10).unwrap());
        assert_eq!(
            fs::read_to_string(sys.join("etc/os-release")).unwrap(),
            "x=1"
        );
        assert_eq!(bundles(&inst), vec![(7, "aos-i-e7".to_string())]);
    }
}
