use std::collections::BTreeMap;
use std::fmt::Write as _;

use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use ring::digest::{SHA256, digest};
use ring::hmac;
use time::OffsetDateTime;

pub(super) const AWS_URI_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'!')
    .add(b'"')
    .add(b'#')
    .add(b'$')
    .add(b'%')
    .add(b'&')
    .add(b'\'')
    .add(b'(')
    .add(b')')
    .add(b'*')
    .add(b'+')
    .add(b',')
    .add(b'/')
    .add(b':')
    .add(b';')
    .add(b'<')
    .add(b'=')
    .add(b'>')
    .add(b'?')
    .add(b'@')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

/// AWS SigV4 签名输入参数。
#[derive(Debug)]
pub struct SigV4Params<'a> {
    /// HTTP 方法（如 `"POST"`）。
    pub method: &'a str,
    /// `Host` 请求头值。
    pub host: &'a str,
    /// 规范化 URI 路径（需预先按 AWS 规则百分号编码）。
    pub canonical_uri: &'a str,
    /// 规范化查询串（无查询参数为空串）。
    pub canonical_query: &'a str,
    /// 目标 AWS 服务名（如 `"bedrock"`）。
    pub service: &'a str,
    /// 目标 AWS 区域（如 `"us-east-1"`）。
    pub region: &'a str,
    /// AWS Access Key ID。
    pub access_key_id: &'a str,
    /// AWS Secret Access Key。
    pub secret_access_key: &'a str,
    /// 可选 STS Session Token。
    pub session_token: Option<&'a str>,
    /// 原始请求体字节。
    pub payload: &'a [u8],
}

/// 生成符合 AWS Signature Version 4 规范的签名 HTTP 头集合（`Authorization` / `x-amz-date` / `x-amz-content-sha256` / 可选 `x-amz-security-token`）。
pub fn sign_sigv4_headers(
    params: &SigV4Params<'_>,
    now: OffsetDateTime,
) -> BTreeMap<String, String> {
    let amz_date = format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    );
    let date_stamp = &amz_date[..8];
    let payload_hash = sha256_hex(params.payload);

    let mut canonical_headers_map = BTreeMap::new();
    canonical_headers_map.insert("host", params.host.to_owned());
    canonical_headers_map.insert("x-amz-content-sha256", payload_hash.clone());
    canonical_headers_map.insert("x-amz-date", amz_date.clone());
    if let Some(tok) = params.session_token {
        canonical_headers_map.insert("x-amz-security-token", tok.to_owned());
    }

    let mut canonical_headers = String::new();
    let mut signed_headers = String::new();
    for (idx, (k, v)) in canonical_headers_map.iter().enumerate() {
        let _ = writeln!(canonical_headers, "{k}:{}", v.trim());
        if idx > 0 {
            signed_headers.push(';');
        }
        signed_headers.push_str(k);
    }

    // AWS SigV4 要求 Canonical URI 对路径段中的保留字符二次编码（如 `%3A` -> `%253A`）
    let sigv4_uri = canonicalize_sigv4_uri(params.canonical_uri);
    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        params.method,
        sigv4_uri,
        params.canonical_query,
        canonical_headers,
        signed_headers,
        payload_hash
    );

    let credential_scope = format!(
        "{date_stamp}/{}/{}/aws4_request",
        params.region, params.service
    );
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );

    let k_date = hmac_sha256(
        format!("AWS4{}", params.secret_access_key).as_bytes(),
        date_stamp.as_bytes(),
    );
    let k_region = hmac_sha256(&k_date, params.region.as_bytes());
    let k_service = hmac_sha256(&k_region, params.service.as_bytes());
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature = hex_encode(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}",
        params.access_key_id
    );

    let mut out = BTreeMap::new();
    out.insert("authorization".to_owned(), authorization);
    out.insert("x-amz-date".to_owned(), amz_date);
    out.insert("x-amz-content-sha256".to_owned(), payload_hash);
    if let Some(tok) = params.session_token {
        out.insert("x-amz-security-token".to_owned(), tok.to_owned());
    }
    out
}

fn canonicalize_sigv4_uri(uri: &str) -> String {
    uri.split('/')
        .map(|seg| utf8_percent_encode(seg, AWS_URI_ENCODE_SET).to_string())
        .collect::<Vec<_>>()
        .join("/")
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex_encode(digest(&SHA256, bytes).as_ref())
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> Vec<u8> {
    let signing_key = hmac::Key::new(hmac::HMAC_SHA256, key);
    hmac::sign(&signing_key, msg).as_ref().to_vec()
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}
