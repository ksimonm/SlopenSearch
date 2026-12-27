//! AWS SigV4 S3-compatible HTTP/HTTPS client (MinIO, LocalStack, R2, AWS S3),
//! backed by pooled `ureq` (rustls) and `quick-xml` for `ListObjectsV2`.

use std::sync::OnceLock;
use std::time::Duration;

use quick_xml::events::Event;
use quick_xml::Reader;
use ring::{digest, hmac};
use serde_json::{Map, Value};

pub struct S3RepoConfig {
    pub bucket: String,
    pub base_path: String,
    pub host_header: String,
    pub use_tls: bool,
    pub path_style: bool,
    pub region: String,
    pub access_key: String,
    pub secret_key: String,
    pub compress: bool,
}

fn s3_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(60)))
            .http_status_as_error(false)
            .build()
            .into()
    })
}

fn contains_ctl(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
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
    if contains_ctl(&bucket) || bucket.contains('/') || bucket.contains(' ') {
        return Err("invalid bucket name for [s3] repository".to_string());
    }
    let mut base_path = settings
        .get("base_path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .trim_matches('/')
        .to_string();
    if contains_ctl(&base_path) {
        return Err("invalid base_path for [s3] repository".to_string());
    }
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
    if contains_ctl(&region) {
        return Err("invalid region for [s3] repository".to_string());
    }
    let raw_ep = settings
        .get("endpoint")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("")
        .trim_end_matches('/');
    if contains_ctl(raw_ep) {
        return Err("invalid endpoint for [s3] repository".to_string());
    }
    let proto_setting = settings
        .get("protocol")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase());
    let (use_tls, host_part) = if raw_ep.is_empty() {
        let tls = proto_setting.as_deref() != Some("http");
        (tls, format!("s3.{}.amazonaws.com", region))
    } else if let Some(rest) = raw_ep.strip_prefix("https://") {
        (true, rest.split('/').next().unwrap_or(rest).to_string())
    } else if let Some(rest) = raw_ep.strip_prefix("http://") {
        (false, rest.split('/').next().unwrap_or(rest).to_string())
    } else {
        let tls = proto_setting.as_deref() != Some("http");
        (tls, raw_ep.split('/').next().unwrap_or(raw_ep).to_string())
    };
    if host_part.is_empty() || contains_ctl(&host_part) {
        return Err("invalid endpoint host for [s3] repository".to_string());
    }
    let path_style = match settings.get("path_style_access") {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.eq_ignore_ascii_case("false"),
        _ => true,
    };
    let effective_host = if path_style {
        host_part
    } else {
        format!("{}.{}", bucket, host_part)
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
    if contains_ctl(&access_key) || contains_ctl(&secret_key) {
        return Err("invalid credentials for [s3] repository".to_string());
    }
    let compress = match settings.get("compress") {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s != "false",
        _ => true,
    };
    Ok(S3RepoConfig {
        bucket,
        base_path,
        host_header: effective_host,
        use_tls,
        path_style,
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

fn url_encode_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b == b'/' || b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn parse_list_bucket_xml(xml: &[u8]) -> Result<(Vec<String>, bool, Option<String>), String> {
    let mut reader = Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut keys = Vec::new();
    let mut is_truncated = false;
    let mut next_token: Option<String> = None;
    let mut current_tag: Option<Vec<u8>> = None;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                current_tag = Some(e.name().as_ref().to_vec());
            }
            Ok(Event::End(_)) => {
                current_tag = None;
            }
            Ok(Event::Text(e)) => {
                if let Some(ref tag) = current_tag {
                    let text = e.unescape().map_err(|err| err.to_string())?.into_owned();
                    match tag.as_slice() {
                        b"Key" => keys.push(text),
                        b"IsTruncated" => is_truncated = text.eq_ignore_ascii_case("true"),
                        b"NextContinuationToken" if !text.is_empty() => next_token = Some(text),
                        _ => {}
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(format!("invalid S3 XML response: {e}")),
            _ => {}
        }
        buf.clear();
    }
    Ok((keys, is_truncated, next_token))
}

impl S3RepoConfig {
    fn sign_and_do(
        &self,
        method: &str,
        key: &str,
        canonical_query: &str,
        body: &[u8],
    ) -> Result<(u16, Vec<u8>), String> {
        if contains_ctl(method) || contains_ctl(key) || contains_ctl(canonical_query) {
            return Err("invalid control character in S3 request".to_string());
        }
        let encoded_key = url_encode_path(key.trim_start_matches('/'));
        let path = if self.path_style {
            if encoded_key.is_empty() {
                format!("/{}", url_encode_query_val(&self.bucket))
            } else {
                format!("/{}/{}", url_encode_query_val(&self.bucket), encoded_key)
            }
        } else if encoded_key.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", encoded_key)
        };
        let scheme = if self.use_tls { "https" } else { "http" };
        let url = if canonical_query.is_empty() {
            format!("{}://{}{}", scheme, self.host_header, path)
        } else {
            format!("{}://{}{}?{}", scheme, self.host_header, path, canonical_query)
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

        let auth_header = if !self.access_key.is_empty() && !self.secret_key.is_empty() {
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
            Some(format!(
                "AWS4-HMAC-SHA256 Credential={}/{}, SignedHeaders={}, Signature={}",
                self.access_key, scope, signed_headers, sig
            ))
        } else {
            None
        };

        let agent = s3_agent();
        let resp = match method {
            "PUT" => {
                let mut req = agent
                    .put(&url)
                    .header("x-amz-date", &amz_date)
                    .header("x-amz-content-sha256", &payload_hash);
                if let Some(ref auth) = auth_header {
                    req = req.header("Authorization", auth);
                }
                req.send(body)
            }
            "DELETE" => {
                let mut req = agent
                    .delete(&url)
                    .header("x-amz-date", &amz_date)
                    .header("x-amz-content-sha256", &payload_hash);
                if let Some(ref auth) = auth_header {
                    req = req.header("Authorization", auth);
                }
                req.call()
            }
            _ => {
                let mut req = agent
                    .get(&url)
                    .header("x-amz-date", &amz_date)
                    .header("x-amz-content-sha256", &payload_hash);
                if let Some(ref auth) = auth_header {
                    req = req.header("Authorization", auth);
                }
                req.call()
            }
        }
        .map_err(|e| format!("S3 HTTP request failed: {e}"))?;

        let status = resp.status().as_u16();
        let body_out = resp
            .into_body()
            .with_config()
            .limit(256 * 1024 * 1024)
            .read_to_vec()
            .map_err(|e| format!("failed reading S3 response: {e}"))?;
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
        let mut keys = Vec::new();
        let mut cont_token: Option<String> = None;
        for _page in 0..1000 {
            let mut params = vec![
                ("list-type", "2".to_string()),
                ("prefix", url_encode_query_val(prefix)),
            ];
            if let Some(ref tok) = cont_token {
                params.push(("continuation-token", url_encode_query_val(tok)));
            }
            // AWS SigV4 requires canonical query parameters sorted by key name.
            params.sort_by(|a, b| a.0.cmp(b.0));
            let q = params
                .iter()
                .map(|(k, v)| format!("{}={}", k, v))
                .collect::<Vec<_>>()
                .join("&");
            let (st, body) = self.sign_and_do("GET", "", &q, &[])?;
            if st >= 300 {
                return Err(format!(
                    "s3 LIST returned {}: {}",
                    st,
                    String::from_utf8_lossy(&body).trim()
                ));
            }
            let (page_keys, truncated, next_tok) = parse_list_bucket_xml(&body)?;
            keys.extend(page_keys);
            if !truncated {
                break;
            }
            match next_tok {
                Some(tok) if !tok.is_empty() => cont_token = Some(tok),
                _ => break,
            }
        }
        Ok(keys)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn s3_config_supports_https_virtual_host_and_rejects_crlf() {
        let m: Map<String, Value> = serde_json::from_value(json!({
            "bucket": "my-bucket",
            "region": "eu-central-1",
            "path_style_access": false
        }))
        .unwrap();
        let cfg = parse_s3_config(&m).unwrap();
        assert!(cfg.use_tls);
        assert!(!cfg.path_style);
        assert_eq!(cfg.host_header, "my-bucket.s3.eu-central-1.amazonaws.com");

        let bad: Map<String, Value> = serde_json::from_value(json!({
            "bucket": "bkt",
            "endpoint": "https://evil.test\r\nX-Injected: 1"
        }))
        .unwrap();
        assert!(parse_s3_config(&bad).is_err());

        let xml = br#"<ListBucketResult><IsTruncated>true</IsTruncated><NextContinuationToken>tok1</NextContinuationToken><Contents><Key>a&amp;b&lt;c&gt;</Key></Contents></ListBucketResult>"#;
        let (keys, trunc, tok) = parse_list_bucket_xml(xml).unwrap();
        assert_eq!(keys, vec!["a&b<c>"]);
        assert!(trunc);
        assert_eq!(tok.as_deref(), Some("tok1"));
        assert_eq!(url_encode_path("dir/my file+1.json"), "dir/my%20file%2B1.json");
    }
}
