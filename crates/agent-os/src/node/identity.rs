//! 节点身份：长期 Ed25519 密钥，每次启动现签自签名证书承载公钥（19）。

use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

use anyhow::{Context, Result, bail};
use base64::Engine;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::URL_SAFE_NO_PAD;

/// Ed25519 SubjectPublicKeyInfo 的固定前缀，其后是 32 字节公钥。
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

pub struct Identity {
    key: rcgen::KeyPair,
    cert: CertificateDer<'static>,
}

impl Identity {
    /// 读取私钥，不存在时生成（目录 0700、文件 0600）。
    pub fn load_or_create(path: &Path, label: &str) -> Result<Self> {
        let key = match std::fs::read_to_string(path) {
            Ok(pem) => rcgen::KeyPair::from_pem(&pem)
                .with_context(|| format!("无法读取身份密钥 {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519)?;
                if let Some(dir) = path.parent() {
                    std::fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o700)
                        .create(dir)
                        .with_context(|| format!("无法创建 {}", dir.display()))?;
                }
                write_private(path, key.serialize_pem().as_bytes())?;
                key
            }
            Err(e) => return Err(e).with_context(|| format!("无法读取 {}", path.display())),
        };
        Self::from_key(key, label)
    }

    pub fn generate(label: &str) -> Result<Self> {
        Self::from_key(rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519)?, label)
    }

    /// 用给定的有效期签证书（测试“证书已过期仍能连接”用）。
    pub fn with_validity(
        self,
        not_before: time::OffsetDateTime,
        not_after: time::OffsetDateTime,
        label: &str,
    ) -> Result<Self> {
        let cert = sign(&self.key, label, Some((not_before, not_after)))?;
        Ok(Self {
            key: self.key,
            cert,
        })
    }

    fn from_key(key: rcgen::KeyPair, label: &str) -> Result<Self> {
        if key.public_key_raw().len() != 32 {
            bail!("身份密钥不是 Ed25519");
        }
        let cert = sign(&key, label, None)?;
        Ok(Self { key, cert })
    }

    pub fn public_raw(&self) -> [u8; 32] {
        let mut out = [0u8; 32];
        out.copy_from_slice(self.key.public_key_raw());
        out
    }

    /// 公钥的文本形式：base64url（无填充）。
    pub fn public_text(&self) -> String {
        encode_key(&self.public_raw())
    }

    pub fn fingerprint(&self) -> String {
        fingerprint(&self.public_raw())
    }

    pub fn cert(&self) -> CertificateDer<'static> {
        self.cert.clone()
    }

    pub fn private_key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key.serialize_der()))
    }
}

fn sign(
    key: &rcgen::KeyPair,
    label: &str,
    validity: Option<(time::OffsetDateTime, time::OffsetDateTime)>,
) -> Result<CertificateDer<'static>> {
    let mut params = rcgen::CertificateParams::new(Vec::<String>::new())?;
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, format!("agent-os {label}"));
    if let Some((a, b)) = validity {
        params.not_before = a;
        params.not_after = b;
    }
    let cert = params.self_signed(key)?;
    Ok(cert.der().clone())
}

pub fn encode_key(raw: &[u8; 32]) -> String {
    B64.encode(raw)
}

pub fn decode_key(s: &str) -> Option<[u8; 32]> {
    let v = B64.decode(s.as_bytes()).ok()?;
    v.try_into().ok()
}

/// 公钥指纹：原始公钥 SHA-256 的十六进制。`main_id` 即 Main 公钥的指纹。
pub fn fingerprint(raw: &[u8; 32]) -> String {
    hex::encode(Sha256::digest(raw))
}

/// 从证书取 Ed25519 公钥。其他算法返回 `None`。
pub fn cert_key(cert: &CertificateDer<'_>) -> Option<[u8; 32]> {
    let ee = webpki::EndEntityCert::try_from(cert).ok()?;
    let spki = ee.subject_public_key_info();
    let der: &[u8] = spki.as_ref();
    let rest = der.strip_prefix(&ED25519_SPKI_PREFIX[..])?;
    rest.try_into().ok()
}

fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let tmp = path.with_extension(format!("tmp-{}", crate::util::random_id("")));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("无法写入 {}", tmp.display()))?;
    f.write_all(data)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// 原子写一个只有本机服务可读的文件（绑定等）。
pub fn write_private_file(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    write_private(path, data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cert_carries_key() {
        let id = Identity::generate("test").unwrap();
        assert_eq!(cert_key(&id.cert()), Some(id.public_raw()));
        assert_eq!(decode_key(&id.public_text()), Some(id.public_raw()));
        assert_eq!(id.fingerprint().len(), 64);
    }

    #[test]
    fn persists() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x/key.pem");
        let a = Identity::load_or_create(&p, "t").unwrap();
        let b = Identity::load_or_create(&p, "t").unwrap();
        assert_eq!(a.public_raw(), b.public_raw());
        use std::os::unix::fs::PermissionsExt;
        let m = std::fs::metadata(&p).unwrap().permissions().mode();
        assert_eq!(m & 0o777, 0o600);
    }
}
