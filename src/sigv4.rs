//! AWS Signature Version 4: verifying the edge's clients and signing the edge's own requests to the
//! store. Header authentication only; presigned (query) authentication is refused by the server.

use hmac::{Hmac, Mac};
use percent_encoding::percent_decode_str;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::macros::format_description;

pub const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
pub const UNSIGNED_PAYLOAD: &str = "UNSIGNED-PAYLOAD";
const ALGORITHM: &str = "AWS4-HMAC-SHA256";
/// Requests more than this far from our clock are refused (as S3 does).
pub const MAX_SKEW_SECS: i64 = 15 * 60;

type HmacSha256 = Hmac<Sha256>;

pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

pub fn signing_key(secret: &str, date: &str, region: &str, service: &str) -> Vec<u8> {
    let k_date = hmac(format!("AWS4{secret}").as_bytes(), date.as_bytes());
    let k_region = hmac(&k_date, region.as_bytes());
    let k_service = hmac(&k_region, service.as_bytes());
    hmac(&k_service, b"aws4_request")
}

/// RFC 3986 encoding as SigV4 requires: unreserved characters stay, everything else is %XX
/// (upper-case hex); `/` stays unless `encode_slash`.
pub fn uri_encode(s: &str, encode_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        let keep = b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'_' | b'.' | b'~')
            || (b == b'/' && !encode_slash);
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn decode(s: &str) -> String {
    percent_decode_str(s).decode_utf8_lossy().into_owned()
}

/// The canonical URI of a path as received (decoded once, then encoded canonically; S3 does not
/// normalise `.` or `..`).
pub fn canonical_uri(raw_path: &str) -> String {
    let p = uri_encode(&decode(raw_path), false);
    if p.is_empty() { "/".to_string() } else { p }
}

/// The canonical query string of a raw query (`a=1&b`): decoded, re-encoded, sorted.
pub fn canonical_query(raw: &str) -> String {
    let mut pairs: Vec<(String, String)> = raw
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| match p.split_once('=') {
            Some((k, v)) => (uri_encode(&decode(k), true), uri_encode(&decode(v), true)),
            None => (uri_encode(&decode(p), true), String::new()),
        })
        .collect();
    pairs.sort();
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

fn collapse_spaces(v: &str) -> String {
    v.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `headers` are (lower-case name, value) pairs as received; several values of one name are
/// joined with `,`.
pub fn canonical_request(
    method: &str,
    raw_path: &str,
    raw_query: &str,
    headers: &[(String, String)],
    signed: &[String],
    payload_hash: &str,
) -> String {
    let mut canon_headers = String::new();
    for name in signed {
        let values: Vec<String> = headers
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, v)| collapse_spaces(v))
            .collect();
        canon_headers.push_str(name);
        canon_headers.push(':');
        canon_headers.push_str(&values.join(","));
        canon_headers.push('\n');
    }
    format!(
        "{method}\n{}\n{}\n{canon_headers}\n{}\n{payload_hash}",
        canonical_uri(raw_path),
        canonical_query(raw_query),
        signed.join(";")
    )
}

pub fn string_to_sign(amz_date: &str, scope: &str, canonical_request: &str) -> String {
    format!(
        "{ALGORITHM}\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    )
}

pub fn signature(secret: &str, date: &str, region: &str, service: &str, sts: &str) -> String {
    hex::encode(hmac(
        &signing_key(secret, date, region, service),
        sts.as_bytes(),
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthHeader {
    pub access_key: String,
    pub date: String,
    pub region: String,
    pub service: String,
    pub signed_headers: Vec<String>,
    pub signature: String,
}

/// Parses `AWS4-HMAC-SHA256 Credential=AK/20130524/us-east-1/s3/aws4_request, SignedHeaders=..., Signature=...`.
pub fn parse_authorization(h: &str) -> Option<AuthHeader> {
    let rest = h.trim().strip_prefix(ALGORITHM)?.trim();
    let mut cred = None;
    let mut signed = None;
    let mut sig = None;
    for part in rest.split(',') {
        let (k, v) = part.trim().split_once('=')?;
        match k.trim() {
            "Credential" => cred = Some(v.trim()),
            "SignedHeaders" => signed = Some(v.trim()),
            "Signature" => sig = Some(v.trim()),
            _ => {}
        }
    }
    let mut c = cred?.split('/');
    let access_key = c.next()?.to_string();
    let date = c.next()?.to_string();
    let region = c.next()?.to_string();
    let service = c.next()?.to_string();
    if c.next()? != "aws4_request" || c.next().is_some() {
        return None;
    }
    let signed_headers: Vec<String> = signed?.split(';').map(|s| s.to_ascii_lowercase()).collect();
    Some(AuthHeader {
        access_key,
        date,
        region,
        service,
        signed_headers,
        signature: sig?.to_ascii_lowercase(),
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum VerifyError {
    Malformed,
    UnknownKey,
    TimeSkew,
    BadSignature,
}

/// Parses `YYYYMMDDTHHMMSSZ`.
pub fn parse_amz_date(s: &str) -> Option<OffsetDateTime> {
    let f = format_description!("[year][month][day]T[hour][minute][second]Z");
    time::PrimitiveDateTime::parse(s, &f)
        .ok()
        .map(|p| p.assume_utc())
}

pub fn format_amz_date(t: OffsetDateTime) -> String {
    let f = format_description!("[year][month][day]T[hour][minute][second]Z");
    t.format(&f).expect("formatting a UTC time cannot fail")
}

/// Verifies a header-signed request. `lookup` maps an access key to its secret. Returns the
/// access key on success.
pub fn verify(
    method: &str,
    raw_path: &str,
    raw_query: &str,
    headers: &[(String, String)],
    now: OffsetDateTime,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<String, VerifyError> {
    let get = |n: &str| {
        headers
            .iter()
            .find(|(k, _)| k == n)
            .map(|(_, v)| v.as_str())
    };
    let auth = parse_authorization(get("authorization").ok_or(VerifyError::Malformed)?)
        .ok_or(VerifyError::Malformed)?;
    let amz_date = get("x-amz-date").ok_or(VerifyError::Malformed)?;
    let when = parse_amz_date(amz_date).ok_or(VerifyError::Malformed)?;
    if !amz_date.starts_with(&auth.date) || auth.service != "s3" {
        return Err(VerifyError::Malformed);
    }
    if (now - when).whole_seconds().abs() > MAX_SKEW_SECS {
        return Err(VerifyError::TimeSkew);
    }
    if !auth.signed_headers.iter().any(|h| h == "host") {
        return Err(VerifyError::Malformed);
    }
    let payload = get("x-amz-content-sha256").ok_or(VerifyError::Malformed)?;
    let secret = lookup(&auth.access_key).ok_or(VerifyError::UnknownKey)?;
    let creq = canonical_request(
        method,
        raw_path,
        raw_query,
        headers,
        &auth.signed_headers,
        payload,
    );
    let scope = format!(
        "{}/{}/{}/aws4_request",
        auth.date, auth.region, auth.service
    );
    let sts = string_to_sign(amz_date, &scope, &creq);
    let expected = signature(&secret, &auth.date, &auth.region, &auth.service, &sts);
    if constant_time_eq(expected.as_bytes(), auth.signature.as_bytes()) {
        Ok(auth.access_key)
    } else {
        Err(VerifyError::BadSignature)
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Signs a request to the store. Returns the headers to add (`x-amz-date`,
/// `x-amz-content-sha256`, `authorization`); `host` and every header in `extra` are signed.
#[allow(clippy::too_many_arguments)]
pub fn sign(
    kp: &crate::creds::KeyPair,
    region: &str,
    method: &str,
    host: &str,
    raw_path: &str,
    raw_query: &str,
    extra: &[(String, String)],
    payload_hash: &str,
    now: OffsetDateTime,
) -> Vec<(String, String)> {
    let amz_date = format_amz_date(now);
    let date = &amz_date[..8];
    let mut headers: Vec<(String, String)> = vec![
        ("host".into(), host.to_string()),
        ("x-amz-content-sha256".into(), payload_hash.to_string()),
        ("x-amz-date".into(), amz_date.clone()),
    ];
    headers.extend(
        extra
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.clone())),
    );
    let mut signed: Vec<String> = headers.iter().map(|(k, _)| k.clone()).collect();
    signed.sort();
    signed.dedup();
    let creq = canonical_request(method, raw_path, raw_query, &headers, &signed, payload_hash);
    let scope = format!("{date}/{region}/s3/aws4_request");
    let sts = string_to_sign(&amz_date, &scope, &creq);
    let sig = signature(&kp.secret_key, date, region, "s3", &sts);
    let auth = format!(
        "{ALGORITHM} Credential={}/{scope}, SignedHeaders={}, Signature={sig}",
        kp.access_key,
        signed.join(";")
    );
    vec![
        ("x-amz-date".into(), amz_date),
        ("x-amz-content-sha256".into(), payload_hash.to_string()),
        ("authorization".into(), auth),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    // The public example key pair of the AWS SigV4 documentation, split so secret scanners do
    // not take it for a real key.
    const AK: &str = concat!("AKIA", "IOSFODNN7EXAMPLE");
    const SK: &str = concat!("wJalrXUtnFEMI/K7MDENG/", "bPxRfiCYEXAMPLEKEY");

    /// The "GET Object" example of the S3 SigV4 header-authentication documentation.
    fn aws_example_headers() -> Vec<(String, String)> {
        vec![
            ("host".into(), "examplebucket.s3.amazonaws.com".into()),
            ("range".into(), "bytes=0-9".into()),
            ("x-amz-content-sha256".into(), EMPTY_SHA256.into()),
            ("x-amz-date".into(), "20130524T000000Z".into()),
        ]
    }

    #[test]
    fn aws_documented_example_signature() {
        let headers = aws_example_headers();
        let signed: Vec<String> = ["host", "range", "x-amz-content-sha256", "x-amz-date"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let creq = canonical_request("GET", "/test.txt", "", &headers, &signed, EMPTY_SHA256);
        let sts = string_to_sign(
            "20130524T000000Z",
            "20130524/us-east-1/s3/aws4_request",
            &creq,
        );
        assert_eq!(
            signature(SK, "20130524", "us-east-1", "s3", &sts),
            "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }

    #[test]
    fn verify_accepts_the_example_and_refuses_tampering() {
        let mut headers = aws_example_headers();
        headers.push((
            "authorization".into(),
            format!("AWS4-HMAC-SHA256 Credential={AK}/20130524/us-east-1/s3/aws4_request,SignedHeaders=host;range;x-amz-content-sha256;x-amz-date,Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"),
        ));
        let now = parse_amz_date("20130524T000500Z").unwrap();
        let lookup = |ak: &str| (ak == AK).then(|| SK.to_string());
        assert_eq!(
            verify("GET", "/test.txt", "", &headers, now, lookup),
            Ok(AK.to_string())
        );
        assert_eq!(
            verify("GET", "/other.txt", "", &headers, now, lookup),
            Err(VerifyError::BadSignature)
        );
        let late = parse_amz_date("20130524T010000Z").unwrap();
        assert_eq!(
            verify("GET", "/test.txt", "", &headers, late, lookup),
            Err(VerifyError::TimeSkew)
        );
        assert_eq!(
            verify("GET", "/test.txt", "", &headers, now, |_| None),
            Err(VerifyError::UnknownKey)
        );
    }

    #[test]
    fn sign_then_verify_round_trip() {
        let kp = crate::creds::KeyPair {
            access_key: AK.into(),
            secret_key: SK.into(),
        };
        let now = parse_amz_date("20261126T120000Z").unwrap();
        let mut headers = vec![("host".to_string(), "127.0.0.1:7090".to_string())];
        let added = sign(
            &kp,
            "us-east-1",
            "PUT",
            "127.0.0.1:7090",
            "/kache-trusted/a%20b/c",
            "x-id=PutObject",
            &[],
            UNSIGNED_PAYLOAD,
            now,
        );
        headers.extend(added);
        let lookup = |ak: &str| (ak == AK).then(|| SK.to_string());
        assert_eq!(
            verify(
                "PUT",
                "/kache-trusted/a%20b/c",
                "x-id=PutObject",
                &headers,
                now,
                lookup
            ),
            Ok(AK.to_string())
        );
    }

    #[test]
    fn canonical_query_sorts_and_encodes() {
        assert_eq!(
            canonical_query("prefix=a b&list-type=2&delimiter=%2F"),
            "delimiter=%2F&list-type=2&prefix=a%20b"
        );
        assert_eq!(canonical_query("uploads"), "uploads=");
    }

    #[test]
    fn canonical_uri_normalises_encoding() {
        assert_eq!(canonical_uri("/b/a=b"), "/b/a%3Db");
        assert_eq!(canonical_uri("/b/a%3Db"), "/b/a%3Db");
        assert_eq!(canonical_uri(""), "/");
    }
}
