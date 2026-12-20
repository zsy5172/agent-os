//! 企业微信附件的 AES-256-CBC 解密（im-entry.md“企业微信适配器”）。IV 为密钥前 16 字节，
//! PKCS#7 填充按 32 字节块计算，与官方 Node.js SDK 一致。边收边解密，末尾两块留到最后去填充。

use aes::cipher::{BlockModeDecrypt, KeyIvInit};
use base64::Engine as _;

type Dec = cbc::Decryptor<aes::Aes256>;

/// 留到最后的密文字节：填充最长 32 字节，正好两块。
const HOLD: usize = 32;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CryptoError {
    #[error("密钥不是 Base64 编码的 32 字节")]
    BadKey,
    #[error("密文长度不是 16 的倍数")]
    BadLength,
    #[error("填充不合法")]
    BadPadding,
}

/// 解码 `aeskey`：标准 Base64，末尾的 `=` 可有可无。
pub fn decode_key(b64: &str) -> Result<[u8; 32], CryptoError> {
    let eng = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
    );
    let k = eng.decode(b64.trim()).map_err(|_| CryptoError::BadKey)?;
    k.try_into().map_err(|_| CryptoError::BadKey)
}

pub struct Decrypt {
    dec: Dec,
    buf: Vec<u8>,
}

impl Decrypt {
    pub fn new(aeskey: &str) -> Result<Self, CryptoError> {
        let key = decode_key(aeskey)?;
        let dec = Dec::new_from_slices(&key, &key[..16]).map_err(|_| CryptoError::BadKey)?;
        Ok(Self {
            dec,
            buf: Vec::new(),
        })
    }

    fn run(&mut self, n: usize) -> Vec<u8> {
        let mut out: Vec<u8> = self.buf.drain(..n).collect();
        for chunk in out.chunks_exact_mut(16) {
            let block: &mut [u8; 16] = chunk.try_into().expect("16 字节");
            self.dec.decrypt_block(block.into());
        }
        out
    }

    /// 送入一段密文，返回可以先写出的明文。
    pub fn update(&mut self, data: &[u8]) -> Vec<u8> {
        self.buf.extend_from_slice(data);
        if self.buf.len() <= HOLD {
            return Vec::new();
        }
        let n = (self.buf.len() - HOLD) / 16 * 16;
        self.run(n)
    }

    /// 解密剩余部分并去掉填充。
    pub fn finish(mut self) -> Result<Vec<u8>, CryptoError> {
        if self.buf.is_empty() || !self.buf.len().is_multiple_of(16) {
            return Err(CryptoError::BadLength);
        }
        let n = self.buf.len();
        let mut tail = self.run(n);
        let pad = *tail.last().ok_or(CryptoError::BadPadding)? as usize;
        if pad == 0 || pad > 32 || pad > tail.len() {
            return Err(CryptoError::BadPadding);
        }
        if tail[tail.len() - pad..].iter().any(|b| *b as usize != pad) {
            return Err(CryptoError::BadPadding);
        }
        tail.truncate(tail.len() - pad);
        Ok(tail)
    }
}

/// 按企业微信的方式加密（测试和模拟服务用）：PKCS#7 填充到 32 字节的倍数。
pub fn encrypt_for_test(aeskey: &str, plain: &[u8]) -> Vec<u8> {
    use aes::cipher::BlockModeEncrypt;
    let key = decode_key(aeskey).expect("测试密钥");
    let mut enc = cbc::Encryptor::<aes::Aes256>::new_from_slices(&key, &key[..16]).expect("密钥");
    let pad = 32 - plain.len() % 32;
    let mut buf = plain.to_vec();
    buf.extend(std::iter::repeat_n(pad as u8, pad));
    for chunk in buf.chunks_exact_mut(16) {
        let block: &mut [u8; 16] = chunk.try_into().expect("16 字节");
        enc.encrypt_block(block.into());
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY";

    #[test]
    fn roundtrip_in_pieces() {
        for len in [0usize, 1, 15, 16, 31, 32, 33, 100, 4096 + 7] {
            let plain: Vec<u8> = (0..len).map(|i| (i * 7) as u8).collect();
            let ct = encrypt_for_test(KEY, &plain);
            assert_eq!(ct.len() % 32, 0);
            let mut d = Decrypt::new(KEY).unwrap();
            let mut out = Vec::new();
            for piece in ct.chunks(13) {
                out.extend(d.update(piece));
            }
            out.extend(d.finish().unwrap());
            assert_eq!(out, plain, "长度 {len}");
        }
    }

    #[test]
    fn rejects_bad_input() {
        assert_eq!(decode_key("short").unwrap_err(), CryptoError::BadKey);
        let mut d = Decrypt::new(KEY).unwrap();
        d.update(&[1u8; 20]);
        assert_eq!(d.finish().unwrap_err(), CryptoError::BadLength);
        // 用另一个密钥解密，填充几乎一定不合法。
        let ct = encrypt_for_test(KEY, b"hello");
        let other = "ZmVkY2JhOTg3NjU0MzIxMGZlZGNiYTk4NzY1NDMyMTA=";
        let mut d = Decrypt::new(other).unwrap();
        d.update(&ct);
        assert_eq!(d.finish().unwrap_err(), CryptoError::BadPadding);
    }
}
