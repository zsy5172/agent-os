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

fn unpack(archive: &Path, dest: &Path) -> Result<()> {
    let f = fs::File::open(archive).with_context(|| format!("打开 {}", archive.display()))?;
    let reader: Box<dyn Read> = if archive.extension().is_some_and(|e| e == "zst") {
        Box::new(zstd::stream::read::Decoder::new(f)?)
    } else {
        Box::new(f)
    };
    let mut ar = tar::Archive::new(reader);
    ar.set_preserve_permissions(true);
    ar.set_preserve_ownerships(true);
    ar.set_unpack_xattrs(false);
    ar.set_overwrite(true);
    // `unpack` 拒绝含 `..` 或绝对路径的条目，并且不经由已解出的符号链接写到目标之外。
    ar.unpack(dest)
        .with_context(|| format!("解包 {}", archive.display()))?;
    Ok(())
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
        if let Err(e) = crate::safefs::remove_tree(&old) {
            tracing::warn!("旧系统目录没有删干净：{e:#}");
        }
    } else {
        fs::rename(&tmp, system)?;
    }
    Ok(())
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
    f.write_all(content.as_bytes())?;
    Ok(())
}

/// 宿主 `resolv.conf` 中非回环的名称服务器。
pub fn host_nameservers() -> Vec<String> {
    let text = fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    text.lines()
        .filter_map(|l| l.trim().strip_prefix("nameserver"))
        .map(str::trim)
        .filter(|a| {
            a.parse::<std::net::IpAddr>()
                .is_ok_and(|ip| !ip.is_loopback())
        })
        .map(str::to_string)
        .collect()
}

/// 每次启动前写 DNS 与主机名。
pub fn prepare_etc(system: &Path) -> Result<()> {
    let mut resolv = String::new();
    for ns in host_nameservers() {
        resolv.push_str(&format!("nameserver {ns}\n"));
    }
    write_etc(system, "resolv.conf", &resolv)?;
    write_etc(system, "hostname", "device\n")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
