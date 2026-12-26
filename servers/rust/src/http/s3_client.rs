//! Minimal AWS SigV4 S3-compatible HTTP/1.1 client (works with MinIO, LocalStack, R2, S3).

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use ring::{digest, hmac};
use serde_json::{Map, Value};

pub struct S3RepoConfig {
    pub bucket: String,
    pub base_path: String,
    pub host_port: String,
    pub host_header: String,
    pub region: String,
    pub access_key: String,
    pub secret_key: String,
    pub compress: bool,
}

pub fn parse_s3_config(settings: &Map<String, Value>) -> Result<S3RepoConfig, String> {
    let bucket = settings
        .get("bucket")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if bucket.is_empty() {
        return Err("bucket setting is required for [s3] repository".to_string());
    }
    let mut base_path = settings
        .get("base_path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .trim_matches('/')
        .to_string();
    if !base_path.is_empty() {
        base_path.push('/');
    }
    let region = settings
        .get("region")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("us-east-1")
        .to_string();
    let raw_ep = settings
        .get("endpoint")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("")
        .trim_end_matches('/');
    let host_part = if raw_ep.is_empty() {
        format!("s3.{}.amazonaws.com:80", region)
    } else {
        let stripped = raw_ep
            .strip_prefix("http://")
            .or_else(|| raw_ep.strip_prefix("https://"))
            .unwrap_or(raw_ep);
        stripped.split('/').next().unwrap_or(stripped).to_string()
    };
    let host_port = if host_part.contains(':') {
        host_part.clone()
    } else {
        format!("{}:80", host_part)
    };
    let access_key = settings
        .get("access_key")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let secret_key = settings
        .get("secret_key")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let compress = match settings.get("compress") {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s != "false",
        _ => true,
    };
    Ok(S3RepoConfig {
        bucket,
        base_path,
        host_port,
        host_header: host_part,
        region,
        access_key,
        secret_key,
        compress,
    })
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn sha256_hex(data: &[u8]) -> String {
    let d = digest::digest(&digest::SHA256, data);
    hex_lower(d.as_ref())
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let k = hmac::Key::new(hmac::HMAC_SHA256, key);
    hmac::sign(&k, data).as_ref().to_vec()
}

fn url_encode_query_val(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

impl S3RepoConfig {
    fn sign_and_do(
        &self,
        method: &str,
        key: &str,
        canonical_query: &str,
        body: &[u8],
    ) -> Result<(u16, Vec<u8>), String> {
        let mut path = format!("/{}", self.bucket);
        if !key.is_empty() {
            path.push('/');
            path.push_str(key.trim_start_matches('/'));
        }
        let target = if canonical_query.is_empty() {
            path.clone()
        } else {
            format!("{}?{}", path, canonical_query)
        };

        let now = jiff::Timestamp::now();
        let dt = now.to_zoned(jiff::tz::TimeZone::UTC);
        let date_stamp = format!("{:04}{:02}{:02}", dt.year(), dt.month(), dt.day());
        let amz_date = format!(
            "{}T{:02}{:02}{:02}Z",
            date_stamp,
            dt.hour(),
            dt.minute(),
            dt.second()
        );
        let payload_hash = sha256_hex(body);

        let mut req_head = format!(
            "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Length: {}\r\nx-amz-date: {}\r\nx-amz-content-sha256: {}\r\n",
            method, target, self.host_header, body.len(), amz_date, payload_hash
        );
        if !self.access_key.is_empty() && !self.secret_key.is_empty() {
            let canonical_headers = format!(
                "host:{}\nx-amz-content-sha256:{}\nx-amz-date:{}\n",
                self.host_header, payload_hash, amz_date
            );
            let signed_headers = "host;x-amz-content-sha256;x-amz-date";
            let canonical_req = format!(
                "{}\n{}\n{}\n{}\n{}\n{}",
                method, path, canonical_query, canonical_headers, signed_headers, payload_hash
            );
            let scope = format!("{}/{}/s3/aws4_request", date_stamp, self.region);
            let string_to_sign = format!(
                "AWS4-HMAC-SHA256\n{}\n{}\n{}",
                amz_date,
                scope,
                sha256_hex(canonical_req.as_bytes())
            );
            let k_date = hmac_sha256(
                format!("AWS4{}", self.secret_key).as_bytes(),
                date_stamp.as_bytes(),
            );
            let k_region = hmac_sha256(&k_date, self.region.as_bytes());
            let k_service = hmac_sha256(&k_region, b"s3");
            let k_signing = hmac_sha256(&k_service, b"aws4_request");
            let sig = hex_lower(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));
            req_head.push_str(&format!(
                "Authorization: AWS4-HMAC-SHA256 Credential={}/{}, SignedHeaders={}, Signature={}\r\n",
                self.access_key, scope, signed_headers, sig
            ));
        }
        req_head.push_str("\r\n");

        let mut stream = TcpStream::connect(&self.host_port)
            .map_err(|e| format!("failed to connect to S3 endpoint {}: {}", self.host_port, e))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
        stream
            .write_all(req_head.as_bytes())
            .map_err(|e| e.to_string())?;
        if !body.is_empty() {
            stream.write_all(body).map_err(|e| e.to_string())?;
        }
        stream.flush().map_err(|e| e.to_string())?;

        let mut resp_bytes = Vec::new();
        stream
            .read_to_end(&mut resp_bytes)
            .map_err(|e| e.to_string())?;
        let sep = resp_bytes
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or_else(|| "malformed HTTP response from S3".to_string())?;
        let head_str = String::from_utf8_lossy(&resp_bytes[..sep]);
        let status: u16 = head_str
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| "missing HTTP status from S3".to_string())?;
        let is_chunked = head_str
            .lines()
            .any(|l| l.to_ascii_lowercase().starts_with("transfer-encoding:") && l.to_ascii_lowercase().contains("chunked"));
        let raw_body = &resp_bytes[sep + 4..];
        let body_out = if is_chunked {
            decode_chunked(raw_body)
        } else {
            raw_body.to_vec()
        };
        Ok((status, body_out))
    }

    pub fn put_object(&self, key: &str, data: &[u8]) -> Result<(), String> {
        let (st, body) = self.sign_and_do("PUT", key, "", data)?;
        if st >= 300 {
            return Err(format!(
                "s3 PUT {} returned {}: {}",
                key,
                st,
                String::from_utf8_lossy(&body).trim()
            ));
        }
        Ok(())
    }

    pub fn get_object(&self, key: &str) -> Result<Option<Vec<u8>>, String> {
        let (st, body) = self.sign_and_do("GET", key, "", &[])?;
        if st == 404 {
            return Ok(None);
        }
        if st >= 300 {
            return Err(format!(
                "s3 GET {} returned {}: {}",
                key,
                st,
                String::from_utf8_lossy(&body).trim()
            ));
        }
        Ok(Some(body))
    }

    pub fn delete_object(&self, key: &str) -> Result<(), String> {
        let (st, body) = self.sign_and_do("DELETE", key, "", &[])?;
        if st >= 300 && st != 404 {
            return Err(format!(
                "s3 DELETE {} returned {}: {}",
                key,
                st,
                String::from_utf8_lossy(&body).trim()
            ));
        }
        Ok(())
    }

    pub fn list_keys(&self, prefix: &str) -> Result<Vec<String>, String> {
        let q = format!("list-type=2&prefix={}", url_encode_query_val(prefix));
        let (st, body) = self.sign_and_do("GET", "", &q, &[])?;
        if st >= 300 {
            return Err(format!(
                "s3 LIST returned {}: {}",
                st,
                String::from_utf8_lossy(&body).trim()
            ));
        }
        let xml = String::from_utf8_lossy(&body);
        let mut keys = Vec::new();
        let mut rest = xml.as_ref();
        while let Some(start) = rest.find("<Key>") {
            let after = &rest[start + 5..];
            if let Some(end) = after.find("</Key>") {
                keys.push(after[..end].to_string());
                rest = &after[end + 6..];
            } else {
                break;
            }
        }
        Ok(keys)
    }
}

fn decode_chunked(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let Some(pos) = data.windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let sz_str = String::from_utf8_lossy(&data[..pos]);
        let sz = usize::from_str_radix(sz_str.trim().split(';').next().unwrap_or("0"), 16)
            .unwrap_or(0);
        data = &data[pos + 2..];
        if sz == 0 || data.len() < sz {
            break;
        }
        out.extend_from_slice(&data[..sz]);
        data = if data.len() >= sz + 2 {
            &data[sz + 2..]
        } else {
            &[]
        };
    }
    out
}
