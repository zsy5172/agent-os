//! 入口密钥的本机加密（22，im-entry.md 的“入口和密钥”）。
//!
//! 密钥文件 `<data_dir>/keys/im.key` 为 32 字节随机数，首次保存密钥时创建，权限 0600，
//! 目录 0700（自定）。数据库里存 `v1:` 加 Base64 的 `nonce ‖ 密文`，用 AES-256-GCM 加密，
//! 附加数据为入口名，密文不能挪给另一个入口。

use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};

const PREFIX: &str = "v1:";

#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("本机密钥文件不存在")]
    MissingKey,
    #[error("本机密钥文件无效")]
    BadKey,
    #[error("密文无法用本机密钥解开")]
    Undecryptable,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub fn key_path(data_dir: &Path) -> PathBuf {
    data_dir.join("keys").join("im.key")
}

fn load(path: &Path) -> Result<LessSafeKey, SecretError> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(SecretError::MissingKey),
        Err(e) => return Err(e.into()),
    };
    let unbound = UnboundKey::new(&AES_256_GCM, &bytes).map_err(|_| SecretError::BadKey)?;
    Ok(LessSafeKey::new(unbound))
}

/// 读取本机密钥，不存在时创建。只在保存密钥时调用。
fn load_or_create(data_dir: &Path) -> Result<LessSafeKey, SecretError> {
    let path = key_path(data_dir);
    match load(&path) {
        Err(SecretError::MissingKey) => {}
        other => return other,
    }
    let dir = path.parent().expect("keys 目录");
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    let mut key = [0u8; 32];
    rand::fill(&mut key[..]);
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
    {
        Ok(mut f) => {
            f.write_all(&key)?;
            f.sync_all()?;
        }
        // 并发创建时以先写成的为准。
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    load(&path)
}

pub fn encrypt(data_dir: &Path, entry: &str, plain: &str) -> Result<String, SecretError> {
    let key = load_or_create(data_dir)?;
    let mut nonce = [0u8; NONCE_LEN];
    rand::fill(&mut nonce[..]);
    let mut buf = plain.as_bytes().to_vec();
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce),
        Aad::from(entry.as_bytes()),
        &mut buf,
    )
    .map_err(|_| SecretError::BadKey)?;
    let mut out = nonce.to_vec();
    out.extend_from_slice(&buf);
    Ok(format!(
        "{PREFIX}{}",
        base64::engine::general_purpose::STANDARD.encode(out)
    ))
}

pub fn decrypt(data_dir: &Path, entry: &str, stored: &str) -> Result<String, SecretError> {
    let key = load(&key_path(data_dir))?;
    let raw = stored
        .strip_prefix(PREFIX)
        .and_then(|b| base64::engine::general_purpose::STANDARD.decode(b).ok())
        .ok_or(SecretError::Undecryptable)?;
    if raw.len() < NONCE_LEN {
        return Err(SecretError::Undecryptable);
    }
    let (n, ct) = raw.split_at(NONCE_LEN);
    let nonce = Nonce::try_assume_unique_for_key(n).map_err(|_| SecretError::Undecryptable)?;
    let mut buf = ct.to_vec();
    let plain = key
        .open_in_place(nonce, Aad::from(entry.as_bytes()), &mut buf)
        .map_err(|_| SecretError::Undecryptable)?;
    String::from_utf8(plain.to_vec()).map_err(|_| SecretError::Undecryptable)
}

/// 末 4 个字符，供页面提示。
pub fn hint(plain: &str) -> String {
    let chars: Vec<char> = plain.chars().collect();
    chars[chars.len().saturating_sub(4)..].iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_binds_entry_name() {
        let dir = tempfile::tempdir().unwrap();
        let c = encrypt(dir.path(), "feishu", "s3cret-value").unwrap();
        assert!(c.starts_with("v1:"));
        assert!(!c.contains("s3cret"));
        assert_eq!(decrypt(dir.path(), "feishu", &c).unwrap(), "s3cret-value");
        assert!(matches!(
            decrypt(dir.path(), "wecom", &c),
            Err(SecretError::Undecryptable)
        ));
        let m = fs::metadata(key_path(dir.path())).unwrap();
        assert_eq!(m.permissions().mode() & 0o777, 0o600);
        fs::remove_file(key_path(dir.path())).unwrap();
        assert!(matches!(
            decrypt(dir.path(), "feishu", &c),
            Err(SecretError::MissingKey)
        ));
        assert_eq!(hint("abcdefgh"), "efgh");
        assert_eq!(hint("ab"), "ab");
    }
}
