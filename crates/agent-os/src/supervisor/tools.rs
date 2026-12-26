//! 工具版本（03、runtime.md 的“工具版本”）。每次启动沙箱时把 `tools_dir` 按内容
//! 固定为 `<data_dir>/tools/<版本号>/`，挂进实例的是这个副本；被 bundle 引用的
//! 版本目录和最近固定的版本不删除。

use std::collections::HashSet;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use super::oci::TOOLS_MOUNT;

pub struct ToolStore {
    src: PathBuf,
    root: PathBuf,
    instances: PathBuf,
    current: PathBuf,
    /// 固定与清理互斥：清理不能删掉刚复制、还没写进 `config.json` 的目录。
    lock: Mutex<()>,
}

/// 固定好的一个版本。持有期间清理不会运行。
pub struct Pinned<'a> {
    pub id: String,
    pub dir: PathBuf,
    _guard: std::sync::MutexGuard<'a, ()>,
}

enum Entry {
    Dir(u32),
    File(u32),
    Link(PathBuf),
}

fn walk(base: &Path, rel: &Path, out: &mut Vec<(PathBuf, Entry)>) -> Result<()> {
    let mut names: Vec<_> = std::fs::read_dir(base.join(rel))
        .with_context(|| format!("无法读取 {}", base.join(rel).display()))?
        .map(|e| e.map(|e| e.file_name()))
        .collect::<std::io::Result<_>>()?;
    names.sort();
    for name in names {
        let r = rel.join(&name);
        let p = base.join(&r);
        let m = std::fs::symlink_metadata(&p)?;
        let mode = m.permissions().mode() & 0o7777;
        if m.file_type().is_symlink() {
            out.push((r, Entry::Link(std::fs::read_link(&p)?)));
        } else if m.is_dir() {
            out.push((r.clone(), Entry::Dir(mode)));
            walk(base, &r, out)?;
        } else if m.is_file() {
            out.push((r, Entry::File(mode)));
        } else {
            bail!("工具目录中有不支持的文件类型：{}", p.display());
        }
    }
    Ok(())
}

/// 按内容计算版本号：排序后的相对路径、类型、权限位和内容。
fn digest(base: &Path, entries: &[(PathBuf, Entry)]) -> Result<String> {
    use std::os::unix::ffi::OsStrExt;
    let mut h = Sha256::new();
    for (rel, e) in entries {
        let path = rel.as_os_str().as_bytes();
        h.update((path.len() as u64).to_be_bytes());
        h.update(path);
        match e {
            Entry::Dir(mode) => {
                h.update(b"d");
                h.update(mode.to_be_bytes());
            }
            Entry::File(mode) => {
                h.update(b"f");
                h.update(mode.to_be_bytes());
                use std::io::Read;
                let mut f = std::fs::File::open(base.join(rel))?;
                let len = f.metadata()?.len();
                h.update(len.to_be_bytes());
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    let n = f.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    h.update(&buf[..n]);
                }
            }
            Entry::Link(target) => {
                let t = target.as_os_str().as_bytes();
                h.update(b"l");
                h.update((t.len() as u64).to_be_bytes());
                h.update(t);
            }
        }
    }
    Ok(hex::encode(&h.finalize()[..8]))
}

fn copy_tree(base: &Path, entries: &[(PathBuf, Entry)], dest: &Path) -> Result<()> {
    std::fs::DirBuilder::new().mode(0o755).create(dest)?;
    for (rel, e) in entries {
        let to = dest.join(rel);
        match e {
            Entry::Dir(_) => std::fs::DirBuilder::new().mode(0o755).create(&to)?,
            Entry::File(mode) => {
                std::fs::copy(base.join(rel), &to)?;
                std::fs::set_permissions(&to, std::fs::Permissions::from_mode(*mode))?;
            }
            Entry::Link(target) => std::os::unix::fs::symlink(target, &to)?,
        }
    }
    std::fs::set_permissions(dest, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

/// 容器 bundle 里记录工具版本目录的注解键（25）。
pub const TOOLS_ANNOTATION: &str = "io.agent-os.tools";

/// bundle 目录里记录了工具版本的文件：容器和 gVisor 是 `config.json`，虚拟机是
/// `vm.json`。
const BUNDLE_FILES: [&str; 2] = ["config.json", "vm.json"];

/// bundle 的记录文件中 `/opt/agent-os` 挂载的来源；容器和虚拟机取注解里的版本目录。
pub fn mounted_tools(config: &Path) -> Option<PathBuf> {
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(config).ok()?).ok()?;
    // 容器的挂载来源是映射挂载点，工具版本目录写在注解里（25）。
    if let Some(dir) = v["annotations"][TOOLS_ANNOTATION].as_str() {
        return Some(PathBuf::from(dir));
    }
    v["mounts"]
        .as_array()?
        .iter()
        .find(|m| m["destination"] == TOOLS_MOUNT)
        .and_then(|m| m["source"].as_str())
        .map(PathBuf::from)
}

impl ToolStore {
    pub fn new(src: &Path, data_dir: &Path) -> Self {
        Self {
            src: src.to_path_buf(),
            root: data_dir.join("tools"),
            current: data_dir.join("tools.current"),
            instances: data_dir.join("instances"),
            lock: Mutex::new(()),
        }
    }

    fn guard(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 固定当前工具目录。返回的版本在 `Pinned` 释放前不会被清理，调用方应在释放前
    /// 把它写进 bundle。
    pub fn pin(&self) -> Result<Pinned<'_>> {
        let guard = self.guard();
        let mut entries = Vec::new();
        walk(&self.src, Path::new(""), &mut entries)?;
        let id = digest(&self.src, &entries)?;
        let dir = self.root.join(&id);
        if !dir.is_dir() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&self.root)
                .context("无法创建工具版本目录")?;
            let tmp = self
                .root
                .join(format!(".tmp-{id}-{}", crate::util::random_token(6)));
            let copied = copy_tree(&self.src, &entries, &tmp)
                .and_then(|_| std::fs::rename(&tmp, &dir).map_err(Into::into));
            if let Err(e) = copied {
                let _ = crate::safefs::remove_tree(&tmp);
                return Err(e.context(format!("无法固定工具版本 {id}")));
            }
        }
        // 在同一把锁内原子切换标记。重启后无需重新读取整个工具树来决定保留哪个版本。
        if std::fs::read_to_string(&self.current).ok().as_ref() != Some(&id) {
            let tmp = self
                .root
                .join(format!(".tmp-current-{}", crate::util::random_token(6)));
            std::fs::write(&tmp, &id)?;
            std::fs::rename(tmp, &self.current)?;
            self.gc_locked();
        }
        Ok(Pinned {
            id,
            dir,
            _guard: guard,
        })
    }

    /// 所有现存 bundle 引用的版本目录。
    fn referenced(&self) -> HashSet<PathBuf> {
        let mut out = HashSet::new();
        let Ok(instances) = std::fs::read_dir(&self.instances) else {
            return out;
        };
        for inst in instances.flatten() {
            let Ok(bundles) = std::fs::read_dir(inst.path().join("bundles")) else {
                continue;
            };
            for b in bundles.flatten() {
                let used = BUNDLE_FILES.map(|f| mounted_tools(&b.path().join(f)));
                out.extend(used.into_iter().flatten());
            }
        }
        out
    }

    /// 保留最近固定的版本，删除其它没有被引用的版本目录和残留的临时目录，返回删除的个数。
    pub fn gc(&self) -> usize {
        let _guard = self.guard();
        self.gc_locked()
    }

    fn gc_locked(&self) -> usize {
        let current = std::fs::read_to_string(&self.current).ok();
        let keep = self.referenced();
        let Ok(dir) = std::fs::read_dir(&self.root) else {
            return 0;
        };
        let mut removed = 0;
        for e in dir.flatten() {
            let p = e.path();
            if keep.contains(&p) || current.as_deref().is_some_and(|id| e.file_name() == id) {
                continue;
            }
            match crate::safefs::remove_tree(&p) {
                Ok(()) => removed += 1,
                Err(err) => tracing::warn!("无法删除工具版本 {}：{err:#}", p.display()),
            }
        }
        if removed > 0 {
            tracing::info!("已清理 {removed} 个不再使用的工具版本");
        }
        removed
    }

    /// 版本目录对应的版本号；不是本库的目录时为 `None`（升级前直接挂载 `tools_dir`）。
    pub fn id_of(&self, dir: &Path) -> Option<String> {
        (dir.parent() == Some(self.root.as_path()))
            .then(|| dir.file_name()?.to_str().map(str::to_string))
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools(dir: &Path) -> PathBuf {
        let src = dir.join("src");
        std::fs::create_dir_all(src.join("bin")).unwrap();
        std::fs::write(src.join("bin/agent"), b"agent v1").unwrap();
        std::fs::set_permissions(
            src.join("bin/agent"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::fs::write(src.join("bin/bash"), b"bash").unwrap();
        std::os::unix::fs::symlink("agent", src.join("bin/agent-link")).unwrap();
        src
    }

    fn bundle(data: &Path, inst: &str, id: &str, source: &Path) {
        let b = data.join("instances").join(inst).join("bundles").join(id);
        std::fs::create_dir_all(&b).unwrap();
        let cfg = serde_json::json!({"mounts": [
            {"destination": "/workspace", "source": "/x"},
            {"destination": TOOLS_MOUNT, "source": source},
        ]});
        std::fs::write(b.join("config.json"), cfg.to_string()).unwrap();
    }

    #[test]
    fn pin_copies_once_per_content_and_gc_keeps_referenced() {
        let t = tempfile::tempdir().unwrap();
        let src = tools(t.path());
        let data = t.path().join("data");
        let store = ToolStore::new(&src, &data);

        let (id1, dir1) = {
            let p = store.pin().unwrap();
            (p.id.clone(), p.dir.clone())
        };
        assert_eq!(id1.len(), 16);
        assert_eq!(store.id_of(&dir1).as_deref(), Some(id1.as_str()));
        assert_eq!(std::fs::read(dir1.join("bin/agent")).unwrap(), b"agent v1");
        let mode = std::fs::metadata(dir1.join("bin/agent"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755);
        assert_eq!(
            std::fs::read_link(dir1.join("bin/agent-link")).unwrap(),
            Path::new("agent")
        );
        // 内容不变：同一版本，不重复复制。
        assert_eq!(store.pin().unwrap().id, id1);
        bundle(&data, "inst-a", "a-e1", &dir1);

        // 升级：内容变化得到新版本，旧版本仍被运行中的沙箱引用。
        std::fs::write(src.join("bin/agent"), b"agent v2").unwrap();
        let (id2, dir2) = {
            let p = store.pin().unwrap();
            (p.id.clone(), p.dir.clone())
        };
        assert_ne!(id1, id2);
        assert_eq!(std::fs::read(dir1.join("bin/agent")).unwrap(), b"agent v1");
        bundle(&data, "inst-b", "b-e1", &dir2);
        // 权限位也算内容。
        std::fs::set_permissions(
            src.join("bin/agent"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let id3 = store.pin().unwrap().id;
        assert_ne!(id3, id2);

        std::fs::create_dir_all(data.join("tools/.tmp-dead-0000")).unwrap();
        // 直接挂载 tools_dir 的旧沙箱：不是本库目录，清理不碰。
        bundle(&data, "inst-c", "c-e1", &src);
        assert_eq!(store.id_of(&src), None);
        assert_eq!(store.gc(), 1, "只删除临时目录");
        assert!(dir1.is_dir() && dir2.is_dir() && src.is_dir());

        // 虚拟机的记录在 vm.json 里，同样算在用。
        let a = data.join("instances/inst-a/bundles/a-e1");
        std::fs::remove_file(a.join("config.json")).unwrap();
        let vm = serde_json::json!({"annotations": {TOOLS_ANNOTATION: dir1}});
        std::fs::write(a.join("vm.json"), vm.to_string()).unwrap();
        assert_eq!(store.gc(), 0);
        assert!(dir1.is_dir());

        // 沙箱删除后 bundle 消失，版本随之清理。
        std::fs::remove_dir_all(a).unwrap();
        assert_eq!(store.gc(), 1);
        assert!(!dir1.exists() && dir2.is_dir());
    }

    #[test]
    fn idle_version_survives_restart_until_replaced() {
        use std::os::unix::fs::MetadataExt;
        let t = tempfile::tempdir().unwrap();
        let src = tools(t.path());
        let data = t.path().join("data");
        let store = ToolStore::new(&src, &data);
        let old = store.pin().unwrap().dir.clone();
        let file = std::fs::File::open(old.join("bin/agent")).unwrap();
        assert_eq!(store.gc(), 0);
        let restarted = ToolStore::new(&src, &data);
        assert_eq!(restarted.gc(), 0);
        let reused = restarted.pin().unwrap().dir.clone();
        assert_eq!(
            file.metadata().unwrap().ino(),
            std::fs::metadata(reused.join("bin/agent")).unwrap().ino()
        );
        std::fs::write(src.join("bin/agent"), b"agent v2").unwrap();
        assert_ne!(restarted.pin().unwrap().dir, old);
        assert!(!old.exists());
    }

    #[test]
    fn unsupported_file_type_fails() {
        let t = tempfile::tempdir().unwrap();
        let src = tools(t.path());
        rustix::fs::mknodat(
            rustix::fs::CWD,
            src.join("fifo"),
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();
        let store = ToolStore::new(&src, &t.path().join("data"));
        let err = store.pin().err().unwrap();
        assert!(format!("{err:#}").contains("不支持的文件类型"), "{err:#}");
        assert_eq!(store.gc(), 0);
    }
}
