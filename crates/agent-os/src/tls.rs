//! 管理端 TLS：自签名证书的生成与续期，证书文件的读取，指纹计算。

use std::io::Write;
use std::net::IpAddr;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use rustls::ServerConfig;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use sha2::{Digest, Sha256};

pub const VALID_DAYS: i64 = 365;
pub const RENEW_BEFORE_DAYS: i64 = 30;

/// ring 提供方。rustls 0.23.48 起标为过时，原因是不含后量子密钥交换；
/// 换用 aws-lc-rs 需要 C 工具链和 CMake，首版保持纯 Rust 构建。
#[allow(deprecated)]
pub fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

pub struct SelfSigned {
    pub dir: PathBuf,
}

impl SelfSigned {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            dir: data_dir.join("admin-tls"),
        }
    }

    pub fn cert_path(&self) -> PathBuf {
        self.dir.join("cert.pem")
    }

    pub fn key_path(&self) -> PathBuf {
        self.dir.join("key.pem")
    }

    fn meta_path(&self) -> PathBuf {
        self.dir.join("not-after")
    }

    /// 证书的到期时间。元数据缺失或无法解析时返回 `None`，调用方据此重新生成。
    pub fn not_after(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        let s = std::fs::read_to_string(self.meta_path()).ok()?;
        crate::util::parse_time(s.trim())
    }

    pub fn needs_renewal(&self) -> bool {
        if !self.cert_path().exists() || !self.key_path().exists() {
            return true;
        }
        match self.not_after() {
            Some(t) => t - chrono::Utc::now() < chrono::Duration::days(RENEW_BEFORE_DAYS),
            None => true,
        }
    }

    /// 读取现有证书，需要时生成新证书。返回 PEM 证书、PEM 私钥和是否新生成。
    pub fn ensure(&self) -> Result<(String, String, bool)> {
        if !self.needs_renewal() {
            let cert = std::fs::read_to_string(self.cert_path())?;
            let key = std::fs::read_to_string(self.key_path())?;
            return Ok((cert, key, false));
        }
        let (cert, key) = self.generate()?;
        Ok((cert, key, true))
    }

    pub fn generate(&self) -> Result<(String, String)> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)
            .with_context(|| format!("无法创建 {}", self.dir.display()))?;
        let mut names = vec![hostname(), "localhost".to_string()];
        for ip in interface_addrs() {
            names.push(ip.to_string());
        }
        names.dedup();
        let mut params = rcgen::CertificateParams::new(names)?;
        params.distinguished_name.push(
            rcgen::DnType::CommonName,
            format!("agent-os admin {}", hostname()),
        );
        let now = time::OffsetDateTime::now_utc();
        params.not_before = now - time::Duration::hours(1);
        params.not_after = now + time::Duration::days(VALID_DAYS);
        let key = rcgen::KeyPair::generate()?;
        let cert = params.self_signed(&key)?;
        let cert_pem = cert.pem();
        let key_pem = key.serialize_pem();
        write_file(&self.key_path(), key_pem.as_bytes(), 0o600)?;
        write_file(&self.cert_path(), cert_pem.as_bytes(), 0o644)?;
        let not_after = chrono::Utc::now() + chrono::Duration::days(VALID_DAYS);
        write_file(
            &self.meta_path(),
            crate::util::fmt_time(not_after).as_bytes(),
            0o644,
        )?;
        Ok((cert_pem, key_pem))
    }
}

/// 临时文件写入后改名，私钥从创建起就是 0600。
fn write_file(path: &Path, data: &[u8], mode: u32) -> Result<()> {
    let tmp = path.with_extension(format!("tmp-{}", crate::util::random_id("")));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)
        .with_context(|| format!("无法写入 {}", tmp.display()))?;
    f.write_all(data)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s.parse::<IpAddr>().is_err())
        .unwrap_or_else(|| "localhost".into())
}

fn interface_addrs() -> Vec<IpAddr> {
    let mut v: Vec<IpAddr> = if_addrs::get_if_addrs()
        .map(|l| l.into_iter().map(|i| i.ip()).collect())
        .unwrap_or_default();
    v.sort();
    v.dedup();
    v
}

pub fn server_config(cert_pem: &str, key_pem: &str) -> Result<Arc<ServerConfig>> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_pem.as_bytes())
        .collect::<std::result::Result<_, _>>()
        .context("证书 PEM 无法解析")?;
    if certs.is_empty() {
        bail!("证书文件中没有证书");
    }
    let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).context("私钥 PEM 无法解析")?;
    let mut cfg = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("证书与私钥不匹配")?;
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

pub fn load_files(cert: &Path, key: &Path) -> Result<Arc<ServerConfig>> {
    let c =
        std::fs::read_to_string(cert).with_context(|| format!("无法读取 {}", cert.display()))?;
    let k = std::fs::read_to_string(key).with_context(|| format!("无法读取 {}", key.display()))?;
    server_config(&c, &k)
}

/// 第一张证书的 SHA-256 指纹，`SHA256:AB:CD:...` 形式。
pub fn fingerprint(cert_pem: &str) -> Result<String> {
    let der = CertificateDer::pem_slice_iter(cert_pem.as_bytes())
        .next()
        .context("没有证书")?
        .context("证书 PEM 无法解析")?;
    let digest = Sha256::digest(der.as_ref());
    let hex: Vec<String> = digest.iter().map(|b| format!("{b:02X}")).collect();
    Ok(format!("SHA256:{}", hex.join(":")))
}
