//! 飞书长连接的帧：protobuf 消息 `pbbp2.Frame`，按 oapi-sdk-go `9e68d3f` 的 `ws/pbbp2.pb.go`
//! 手写编解码（im-entry.md 自定 8）。

/// 控制帧（ping、pong）。
pub const METHOD_CONTROL: i32 = 0;
/// 数据帧（event、card）。
pub const METHOD_DATA: i32 = 1;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Frame {
    pub seq_id: u64,
    pub log_id: u64,
    pub service: i32,
    pub method: i32,
    pub headers: Vec<(String, String)>,
    pub payload_encoding: String,
    pub payload_type: String,
    pub payload: Vec<u8>,
    pub log_id_new: String,
}

#[derive(Debug, thiserror::Error)]
#[error("帧格式错误：{0}")]
pub struct DecodeError(&'static str);

impl Frame {
    pub fn header(&self, key: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    pub fn header_int(&self, key: &str) -> i64 {
        self.header(key).and_then(|v| v.parse().ok()).unwrap_or(0)
    }

    pub fn ping(service: i32) -> Self {
        Self {
            method: METHOD_CONTROL,
            service,
            headers: vec![("type".into(), "ping".into())],
            ..Default::default()
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64 + self.payload.len());
        // proto2 的 required 字段（1–4）总是写出。
        put_varint_field(&mut out, 1, self.seq_id);
        put_varint_field(&mut out, 2, self.log_id);
        put_varint_field(&mut out, 3, self.service as i64 as u64);
        put_varint_field(&mut out, 4, self.method as i64 as u64);
        for (k, v) in &self.headers {
            let mut h = Vec::with_capacity(k.len() + v.len() + 4);
            put_bytes_field(&mut h, 1, k.as_bytes());
            put_bytes_field(&mut h, 2, v.as_bytes());
            put_bytes_field(&mut out, 5, &h);
        }
        if !self.payload_encoding.is_empty() {
            put_bytes_field(&mut out, 6, self.payload_encoding.as_bytes());
        }
        if !self.payload_type.is_empty() {
            put_bytes_field(&mut out, 7, self.payload_type.as_bytes());
        }
        if !self.payload.is_empty() {
            put_bytes_field(&mut out, 8, &self.payload);
        }
        if !self.log_id_new.is_empty() {
            put_bytes_field(&mut out, 9, self.log_id_new.as_bytes());
        }
        out
    }

    pub fn decode(buf: &[u8]) -> Result<Self, DecodeError> {
        let mut f = Frame::default();
        let mut r = Reader { buf, pos: 0 };
        while !r.done() {
            let tag = r.varint()?;
            let (field, wt) = (tag >> 3, (tag & 7) as u8);
            match (field, wt) {
                (1, 0) => f.seq_id = r.varint()?,
                (2, 0) => f.log_id = r.varint()?,
                (3, 0) => f.service = r.varint()? as i32,
                (4, 0) => f.method = r.varint()? as i32,
                (5, 2) => {
                    let mut h = Reader {
                        buf: r.bytes()?,
                        pos: 0,
                    };
                    let (mut k, mut v) = (String::new(), String::new());
                    while !h.done() {
                        let t = h.varint()?;
                        match (t >> 3, (t & 7) as u8) {
                            (1, 2) => k = h.string()?,
                            (2, 2) => v = h.string()?,
                            (_, w) => h.skip(w)?,
                        }
                    }
                    f.headers.push((k, v));
                }
                (6, 2) => f.payload_encoding = r.string()?,
                (7, 2) => f.payload_type = r.string()?,
                (8, 2) => f.payload = r.bytes()?.to_vec(),
                (9, 2) => f.log_id_new = r.string()?,
                (_, w) => r.skip(w)?,
            }
        }
        Ok(f)
    }
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn put_varint_field(out: &mut Vec<u8>, field: u64, v: u64) {
    put_varint(out, field << 3);
    put_varint(out, v);
}

fn put_bytes_field(out: &mut Vec<u8>, field: u64, b: &[u8]) {
    put_varint(out, (field << 3) | 2);
    put_varint(out, b.len() as u64);
    out.extend_from_slice(b);
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn done(&self) -> bool {
        self.pos >= self.buf.len()
    }

    fn varint(&mut self) -> Result<u64, DecodeError> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let b = *self.buf.get(self.pos).ok_or(DecodeError("varint 截断"))?;
            self.pos += 1;
            v |= u64::from(b & 0x7f) << shift;
            if b < 0x80 {
                return Ok(v);
            }
        }
        Err(DecodeError("varint 过长"))
    }

    fn bytes(&mut self) -> Result<&'a [u8], DecodeError> {
        let n = usize::try_from(self.varint()?).map_err(|_| DecodeError("长度过大"))?;
        let end = self
            .pos
            .checked_add(n)
            .filter(|e| *e <= self.buf.len())
            .ok_or(DecodeError("长度越界"))?;
        let b = &self.buf[self.pos..end];
        self.pos = end;
        Ok(b)
    }

    fn string(&mut self) -> Result<String, DecodeError> {
        String::from_utf8(self.bytes()?.to_vec()).map_err(|_| DecodeError("字符串不是 UTF-8"))
    }

    fn skip(&mut self, wt: u8) -> Result<(), DecodeError> {
        let n = match wt {
            0 => {
                self.varint()?;
                return Ok(());
            }
            1 => 8,
            2 => {
                self.bytes()?;
                return Ok(());
            }
            5 => 4,
            _ => return Err(DecodeError("未知的线路类型")),
        };
        if self.pos + n > self.buf.len() {
            return Err(DecodeError("字段截断"));
        }
        self.pos += n;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let f = Frame {
            seq_id: 300,
            log_id: u64::MAX,
            service: 7,
            method: METHOD_DATA,
            headers: vec![("type".into(), "event".into()), ("sum".into(), "1".into())],
            payload_encoding: String::new(),
            payload_type: String::new(),
            payload: b"{\"a\":1}".to_vec(),
            log_id_new: "x".into(),
        };
        let g = Frame::decode(&f.encode()).unwrap();
        assert_eq!(f, g);
        assert_eq!(g.header("type"), Some("event"));
        assert_eq!(g.header_int("sum"), 1);
    }

    #[test]
    fn known_bytes() {
        // ping 帧：SeqID=0 LogID=0 service=5 method=0 headers=[type:ping]
        let b = Frame::ping(5).encode();
        assert_eq!(
            b,
            [
                0x08, 0, 0x10, 0, 0x18, 5, 0x20, 0, 0x2a, 12, 0x0a, 4, b't', b'y', b'p', b'e',
                0x12, 4, b'p', b'i', b'n', b'g'
            ]
        );
        assert!(Frame::decode(&[0x2a, 50]).is_err());
        // 未知字段被跳过。
        let mut b = Frame::ping(1).encode();
        b.extend_from_slice(&[0x50, 1, 0x5d, 1, 2, 3, 4]);
        assert_eq!(Frame::decode(&b).unwrap().service, 1);
    }
}
