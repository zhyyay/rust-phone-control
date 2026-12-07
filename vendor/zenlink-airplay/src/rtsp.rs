//! RTSP framing as AirPlay uses it: a header block ending in a blank line, then
//! `Content-Length` bytes of body; replies carry the request's CSeq.

use std::collections::HashMap;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};

pub struct Request {
    pub method: String,
    pub url: String,
    /// Lower-case names.
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

/// Biggest header block or body accepted (iOS sends a few kB at most).
const LIMIT: usize = 1 << 20;

/// The next request, with transport/framing failures kept distinct from EOF.
pub async fn read_detailed<R: AsyncBufRead + Unpin>(
    r: &mut R,
) -> Result<Option<Request>, String> {
    let mut head = Vec::new();
    loop {
        // Bounded read: a peer that never sends a newline must not grow the buffer forever.
        let left = (LIMIT + 1).saturating_sub(head.len()) as u64;
        let n = (&mut *r)
            .take(left)
            .read_until(b'\\n', &mut head)
            .await
            .map_err(|error| format!("RTSP header read error: {error}"))?;
        if n == 0 {
            return if head.is_empty() {
                Ok(None)
            } else {
                Err("RTSP peer closed in the middle of a header".into())
            };
        }
        if head.len() > LIMIT {
            return Err(format!("RTSP header exceeded {LIMIT} bytes"));
        }
        if head == b"\\r\\n" {
            head.clear(); // a stray blank line between requests
        } else if head.ends_with(b"\\r\\n\\r\\n") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&head);
    let mut lines = text.split("\\r\\n");
    let first_line = lines
        .next()
        .ok_or_else(|| "RTSP request line is missing".to_string())?;
    let mut first = first_line.split(' ');
    let method = first
        .next()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "RTSP request method is missing".to_string())?
        .to_string();
    let url = first.next().unwrap_or("").to_string();
    let headers: HashMap<String, String> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(key, value)| (key.trim().to_lowercase(), value.trim().to_string()))
        .collect();
    let len: usize = match headers.get("content-length") {
        Some(value) => value
            .parse()
            .map_err(|_| format!("invalid RTSP Content-Length: {value:?}"))?,
        None => 0,
    };
    if len > LIMIT {
        return Err(format!("RTSP body exceeded {LIMIT} bytes (Content-Length={len})"));
    }
    let mut body = vec![0; len];
    r.read_exact(&mut body)
        .await
        .map_err(|error| format!("RTSP body read error (expected {len} bytes): {error}"))?;
    Ok(Some(Request {
        method,
        url,
        headers,
        body,
    }))
}

/// Backwards-compatible convenience reader; detailed callers should use [read_detailed].
pub async fn read<R: AsyncBufRead + Unpin>(r: &mut R) -> Option<Request> {
    read_detailed(r).await.ok().flatten()
}

pub fn reply(status: &str, cseq: &str, extra: &[(&str, String)], body: &[u8]) -> Vec<u8> {
    let mut s = format!(
        "RTSP/1.0 {status}\r\nCSeq: {cseq}\r\nServer: AirTunes/{}\r\n",
        crate::info::SOURCE_VERSION
    );
    for (k, v) in extra {
        s.push_str(&format!("{k}: {v}\r\n"));
    }
    s.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    let mut out = s.into_bytes();
    out.extend_from_slice(body);
    out
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn reads_requests_back_to_back() {
        let raw = b"POST /pair-verify RTSP/1.0\r\nCSeq: 3\r\nContent-Length: 4\r\nX-Apple: a:b\r\n\r\nabcdGET /info RTSP/1.0\r\nCSeq: 4\r\n\r\n";
        let mut r = tokio::io::BufReader::new(&raw[..]);
        let a = super::read(&mut r).await.unwrap();
        assert_eq!(
            (a.method.as_str(), a.url.as_str(), &a.body[..]),
            ("POST", "/pair-verify", &b"abcd"[..])
        );
        assert_eq!(a.headers["x-apple"], "a:b");
        let b = super::read(&mut r).await.unwrap();
        assert_eq!(
            (b.method.as_str(), b.headers["cseq"].as_str()),
            ("GET", "4")
        );
        assert!(super::read(&mut r).await.is_none());
        let out = super::reply("200 OK", "4", &[("Content-Type", "x".into())], b"hi");
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "RTSP/1.0 200 OK\r\nCSeq: 4\r\nServer: AirTunes/220.68\r\nContent-Type: x\r\nContent-Length: 2\r\n\r\nhi"
        );
    }
}
