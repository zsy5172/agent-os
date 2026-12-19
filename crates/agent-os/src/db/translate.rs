//! 把以 SQLite 写法为准的语句改写成 PostgreSQL 能执行的形式。只做两件事：
//! `?N` → `$N`；`json_extract(列,'$.键')` → `(列::jsonb->>'键')`。字符串字面量
//! 和带引号的标识符原样保留，注释（`--` 到行尾、`/* … */`）原样保留且不在其中改写。
//! 其余写法要求两种后端通用，见 `docs/implementation/storage.md` 的“SQL 写法”。
//! 不支持的写法返回错误，不 panic：panic 会发生在持有存储连接锁的时候。

/// 改写失败的原因（语句本身写法不受支持）。
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct Unsupported(pub String);

pub fn to_postgres(sql: &str) -> Result<String, Unsupported> {
    let b = sql.as_bytes();
    let mut out = String::with_capacity(sql.len() + 16);
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        match c {
            b'\'' | b'"' => {
                let end = quoted_end(b, i);
                out.push_str(&sql[i..end]);
                i = end;
            }
            b'-' if b.get(i + 1) == Some(&b'-') => {
                let end = sql[i..].find('\n').map_or(b.len(), |n| i + n);
                out.push_str(&sql[i..end]);
                i = end;
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let end = sql[i + 2..].find("*/").map_or(b.len(), |n| i + 2 + n + 2);
                out.push_str(&sql[i..end]);
                i = end;
            }
            b'?' => {
                let mut j = i + 1;
                while j < b.len() && b[j].is_ascii_digit() {
                    j += 1;
                }
                if j == i + 1 {
                    return Err(Unsupported(format!("匿名参数 ? 不受支持，请写 ?N: {sql}")));
                }
                out.push('$');
                out.push_str(&sql[i + 1..j]);
                i = j;
            }
            _ if starts_with_ci(b, i, b"json_extract(") && word_start(b, i) => {
                match json_extract(sql, i + "json_extract(".len()) {
                    Some((col, key, end)) => {
                        out.push_str(&format!("({col}::jsonb->>'{key}')"));
                        i = end;
                    }
                    None => {
                        return Err(Unsupported(format!(
                            "json_extract 只支持 json_extract(列,'$.键'): {sql}"
                        )));
                    }
                }
            }
            _ => {
                let Some(ch) = sql[i..].chars().next() else {
                    break;
                };
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    Ok(out)
}

fn quoted_end(b: &[u8], start: usize) -> usize {
    let q = b[start];
    let mut i = start + 1;
    while i < b.len() {
        if b[i] == q {
            if i + 1 < b.len() && b[i + 1] == q {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    b.len()
}

fn starts_with_ci(b: &[u8], i: usize, pat: &[u8]) -> bool {
    b.len() >= i + pat.len() && b[i..i + pat.len()].eq_ignore_ascii_case(pat)
}

fn word_start(b: &[u8], i: usize) -> bool {
    i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_')
}

/// 解析 `列,'$.键')`，返回列、键和右括号之后的位置。
fn json_extract(sql: &str, start: usize) -> Option<(String, String, usize)> {
    let rest = &sql[start..];
    let comma = rest.find(',')?;
    let col = rest[..comma].trim();
    if col.is_empty()
        || !col
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'.')
    {
        return None;
    }
    let after = rest[comma + 1..].trim_start();
    let key_part = after.strip_prefix("'$.")?;
    let close = key_part.find('\'')?;
    let key = &key_part[..close];
    if key.is_empty() || !key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
        return None;
    }
    let tail = &key_part[close + 1..];
    let tail_trim = tail.trim_start();
    let paren = tail_trim.strip_prefix(')')?;
    let consumed = rest.len() - paren.len();
    Some((col.to_string(), key.to_string(), start + consumed))
}

#[cfg(test)]
mod tests {
    use super::to_postgres;

    #[test]
    fn placeholders() {
        assert_eq!(
            to_postgres("SELECT a FROM t WHERE x=?1 AND y=?12 OR z=?1").unwrap(),
            "SELECT a FROM t WHERE x=$1 AND y=$12 OR z=$1"
        );
    }

    #[test]
    fn literals_untouched() {
        assert_eq!(
            to_postgres("SELECT '?1', \"a?2\" FROM t WHERE b='it''s ?3' AND c=?4").unwrap(),
            "SELECT '?1', \"a?2\" FROM t WHERE b='it''s ?3' AND c=$4"
        );
    }

    #[test]
    fn json_fields() {
        assert_eq!(
            to_postgres(
                "WHERE json_extract(payload,'$.kind')='booted' AND json_extract(t.payload, '$.script_id')=s.id"
            )
            .unwrap(),
            "WHERE (payload::jsonb->>'kind')='booted' AND (t.payload::jsonb->>'script_id')=s.id"
        );
    }

    #[test]
    fn non_ascii_kept() {
        assert_eq!(
            to_postgres("UPDATE o SET error='服务重启' WHERE id=?1").unwrap(),
            "UPDATE o SET error='服务重启' WHERE id=$1"
        );
    }

    #[test]
    fn unsupported_forms_are_errors() {
        assert!(to_postgres("SELECT ? FROM t").is_err());
        assert!(to_postgres("SELECT json_extract(a, b) FROM t").is_err());
    }

    #[test]
    fn comments_untouched() {
        assert_eq!(
            to_postgres("SELECT a -- 是 ?1 吗\nFROM t /* ? json_extract(x) */ WHERE b=?2").unwrap(),
            "SELECT a -- 是 ?1 吗\nFROM t /* ? json_extract(x) */ WHERE b=$2"
        );
    }
}
