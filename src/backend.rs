//! The edge's client of the store (one S3 bucket, path-style, SigV4).

use crate::config::BackendConfig;
use crate::creds::{KeyPair, read_key_pair};
use crate::sigv4::{self, EMPTY_SHA256, sha256_hex, uri_encode};
use anyhow::{Context, Result, anyhow, bail};
use md5::{Digest as _, Md5};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::Duration;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::io::AsyncWriteExt;

/// Objects up to this size go up in one PUT; larger ones in parts of this size.
pub const PART_SIZE: u64 = 64 * 1024 * 1024;

/// How long a request with a body of `len` bytes may take: two minutes plus the time the body needs at
/// 64 KiB/s. A slow line (many uploads sharing a home uplink) finishes; a dead connection still ends.
pub fn upload_deadline(len: u64) -> Duration {
    Duration::from_secs(120 + len / (64 * 1024))
}

#[derive(Clone)]
pub struct Backend {
    client: reqwest::Client,
    /// For requests with a body: no read timeout (nothing comes back while a body goes out), a deadline per
    /// request from its size instead (`upload_deadline`).
    upload_client: reqwest::Client,
    base: String,
    host: String,
    region: String,
    bucket: String,
    kp: KeyPair,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListEntry {
    pub key: String,
    pub size: u64,
    /// Unix seconds.
    pub last_modified: i64,
}

#[derive(Debug, Clone)]
pub struct Fetched {
    pub size: u64,
    pub etag: Option<String>,
    pub content_type: Option<String>,
}

impl Backend {
    pub fn from_config(cfg: &BackendConfig) -> Result<Backend> {
        let kp = read_key_pair(&cfg.credentials_file)?;
        Backend::with_ca(
            &cfg.endpoint,
            &cfg.region,
            &cfg.bucket,
            kp,
            cfg.ca_file.as_deref(),
        )
    }

    pub fn new(endpoint: &str, region: &str, bucket: &str, kp: KeyPair) -> Result<Backend> {
        Backend::with_ca(endpoint, region, bucket, kp, None)
    }

    /// Like `new`, trusting the PEM certificates in `ca_file` in addition to the public roots.
    pub fn with_ca(
        endpoint: &str,
        region: &str,
        bucket: &str,
        kp: KeyPair,
        ca_file: Option<&Path>,
    ) -> Result<Backend> {
        let base = endpoint.trim_end_matches('/').to_string();
        let host = base
            .strip_prefix("https://")
            .or_else(|| base.strip_prefix("http://"))
            .ok_or_else(|| anyhow!("endpoint must start with http:// or https://"))?
            .split('/')
            .next()
            .unwrap_or_default()
            .to_string();
        if host.is_empty() {
            bail!("endpoint has no host");
        }
        let certs = match ca_file {
            Some(ca) => {
                let pem = std::fs::read(ca).with_context(|| format!("reading {}", ca.display()))?;
                reqwest::Certificate::from_pem_bundle(&pem)
                    .with_context(|| format!("parsing {}", ca.display()))?
            }
            None => Vec::new(),
        };
        let builder = || {
            let mut b = reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .pool_idle_timeout(Duration::from_secs(60))
                .tcp_keepalive(Duration::from_secs(30));
            for cert in &certs {
                b = b.add_root_certificate(cert.clone());
            }
            b
        };
        let client = builder().read_timeout(Duration::from_secs(120)).build()?;
        let upload_client = builder().build()?;
        Ok(Backend {
            client,
            upload_client,
            base,
            host,
            region: region.into(),
            bucket: bucket.into(),
            kp,
        })
    }

    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    /// The same endpoint and key, another bucket.
    pub fn for_bucket(&self, bucket: &str) -> Backend {
        Backend {
            bucket: bucket.into(),
            ..self.clone()
        }
    }

    fn object_path(&self, key: &str) -> String {
        format!("/{}/{}", self.bucket, uri_encode(key, false))
    }

    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &str,
        extra: &[(String, String)],
        body: Option<Vec<u8>>,
    ) -> Result<reqwest::Response> {
        let payload_hash = match &body {
            Some(b) => sha256_hex(b),
            None => EMPTY_SHA256.to_string(),
        };
        let signed = sigv4::sign(
            &self.kp,
            &self.region,
            method.as_str(),
            &self.host,
            path,
            query,
            extra,
            &payload_hash,
            OffsetDateTime::now_utc(),
        );
        let url = if query.is_empty() {
            format!("{}{}", self.base, path)
        } else {
            format!("{}{}?{}", self.base, path, query)
        };
        let mut req = match &body {
            Some(b) => self
                .upload_client
                .request(method, url)
                .timeout(upload_deadline(b.len() as u64)),
            None => self.client.request(method, url),
        };
        for (k, v) in extra.iter().chain(signed.iter()) {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(b) = body {
            req = req.body(b);
        }
        Ok(req.send().await?)
    }

    async fn expect_ok(resp: reqwest::Response, what: &str) -> Result<reqwest::Response> {
        if resp.status().is_success() {
            return Ok(resp);
        }
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        bail!(
            "{what}: HTTP {status}: {}",
            text.chars().take(300).collect::<String>()
        )
    }

    /// The object's size, or `None` when it does not exist.
    pub async fn head(&self, key: &str) -> Result<Option<u64>> {
        let resp = self
            .send(reqwest::Method::HEAD, &self.object_path(key), "", &[], None)
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let resp = Self::expect_ok(resp, "HEAD").await?;
        Ok(resp.content_length())
    }

    /// Downloads the object into `dest` (created or truncated). `None` when it does not exist.
    pub async fn get_to_file(&self, key: &str, dest: &Path) -> Result<Option<Fetched>> {
        let resp = self
            .send(reqwest::Method::GET, &self.object_path(key), "", &[], None)
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let mut resp = Self::expect_ok(resp, "GET").await?;
        let etag = resp
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim_matches('"').to_string());
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        let expected = resp.content_length();
        let mut f = tokio::fs::File::create(dest)
            .await
            .with_context(|| format!("creating {}", dest.display()))?;
        let mut size = 0u64;
        while let Some(chunk) = resp.chunk().await? {
            size += chunk.len() as u64;
            f.write_all(&chunk).await?;
        }
        f.flush().await?;
        if let Some(e) = expected
            && e != size
        {
            bail!("GET {key}: got {size} of {e} bytes");
        }
        Ok(Some(Fetched {
            size,
            etag,
            content_type,
        }))
    }

    pub async fn get_bytes(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let resp = self
            .send(reqwest::Method::GET, &self.object_path(key), "", &[], None)
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let resp = Self::expect_ok(resp, "GET").await?;
        Ok(Some(resp.bytes().await?.to_vec()))
    }

    pub async fn put_bytes(
        &self,
        key: &str,
        data: Vec<u8>,
        content_type: Option<&str>,
    ) -> Result<()> {
        let mut extra = Vec::new();
        if let Some(ct) = content_type {
            extra.push(("content-type".to_string(), ct.to_string()));
        }
        let resp = self
            .send(
                reqwest::Method::PUT,
                &self.object_path(key),
                "",
                &extra,
                Some(data),
            )
            .await?;
        Self::expect_ok(resp, "PUT").await?;
        Ok(())
    }

    /// Uploads `len` bytes from the start of `path` (an edge store file: body first, trailer after).
    pub async fn put_file(
        &self,
        key: &str,
        path: &Path,
        len: u64,
        content_type: Option<&str>,
    ) -> Result<()> {
        if len <= PART_SIZE {
            let data = read_range(path, 0, len).await?;
            return self.put_bytes(key, data, content_type).await;
        }
        // Multipart: parts 1..n-1 of PART_SIZE, the last one not larger (the store requires equal parts).
        let opath = self.object_path(key);
        let mut extra = Vec::new();
        if let Some(ct) = content_type {
            extra.push(("content-type".to_string(), ct.to_string()));
        }
        let resp = self
            .send(reqwest::Method::POST, &opath, "uploads=", &extra, None)
            .await?;
        let xml = Self::expect_ok(resp, "CreateMultipartUpload")
            .await?
            .text()
            .await?;
        let upload_id =
            crate::xml::first_text(&xml, "UploadId")?.ok_or_else(|| anyhow!("no UploadId"))?;
        let qid = uri_encode(&upload_id, true);
        let result: Result<()> = async {
            let mut etags = Vec::new();
            let mut off = 0u64;
            let mut n = 1u32;
            while off < len {
                let this = PART_SIZE.min(len - off);
                let data = read_range(path, off, this).await?;
                let q = format!("partNumber={n}&uploadId={qid}");
                let resp = self
                    .send(reqwest::Method::PUT, &opath, &q, &[], Some(data))
                    .await?;
                let resp = Self::expect_ok(resp, "UploadPart").await?;
                let etag = resp
                    .headers()
                    .get("etag")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .trim_matches('"')
                    .to_string();
                etags.push(etag);
                off += this;
                n += 1;
            }
            let body = crate::xml::complete_multipart_body(&etags).into_bytes();
            let resp = self
                .send(
                    reqwest::Method::POST,
                    &opath,
                    &format!("uploadId={qid}"),
                    &[],
                    Some(body),
                )
                .await?;
            let text = Self::expect_ok(resp, "CompleteMultipartUpload")
                .await?
                .text()
                .await?;
            if text.contains("<Error>") {
                bail!(
                    "CompleteMultipartUpload: {}",
                    text.chars().take(300).collect::<String>()
                );
            }
            Ok(())
        }
        .await;
        if result.is_err() {
            let _ = self
                .send(
                    reqwest::Method::DELETE,
                    &opath,
                    &format!("uploadId={qid}"),
                    &[],
                    None,
                )
                .await;
        }
        result
    }

    /// One page of a listing.
    pub async fn list_page(
        &self,
        prefix: &str,
        token: Option<&str>,
    ) -> Result<(Vec<ListEntry>, Option<String>)> {
        let mut q = format!(
            "list-type=2&max-keys=1000&prefix={}",
            uri_encode(prefix, true)
        );
        if let Some(t) = token {
            q.push_str(&format!("&continuation-token={}", uri_encode(t, true)));
        }
        let resp = self
            .send(
                reqwest::Method::GET,
                &format!("/{}", self.bucket),
                &q,
                &[],
                None,
            )
            .await?;
        let xml = Self::expect_ok(resp, "ListObjectsV2").await?.text().await?;
        let mut out = Vec::new();
        for r in crate::xml::records(&xml, "Contents")? {
            let key = r.get("Key").cloned().unwrap_or_default();
            let size = r
                .get("Size")
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(0);
            let last_modified = r
                .get("LastModified")
                .and_then(|s| OffsetDateTime::parse(s.trim(), &Rfc3339).ok())
                .map(|t| t.unix_timestamp())
                .unwrap_or(0);
            out.push(ListEntry {
                key,
                size,
                last_modified,
            });
        }
        let truncated =
            crate::xml::first_text(&xml, "IsTruncated")?.is_some_and(|t| t.trim() == "true");
        let next = if truncated {
            crate::xml::first_text(&xml, "NextContinuationToken")?
        } else {
            None
        };
        if truncated && next.is_none() {
            bail!("listing truncated without a continuation token");
        }
        Ok((out, next))
    }

    pub async fn list_all(&self, prefix: &str) -> Result<Vec<ListEntry>> {
        let mut out = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let (page, next) = self.list_page(prefix, token.as_deref()).await?;
            out.extend(page);
            match next {
                Some(t) => token = Some(t),
                None => return Ok(out),
            }
        }
    }

    /// The account's bucket names.
    pub async fn list_buckets(&self) -> Result<Vec<String>> {
        let resp = self.send(reqwest::Method::GET, "/", "", &[], None).await?;
        let xml = Self::expect_ok(resp, "ListBuckets").await?.text().await?;
        Ok(crate::xml::records(&xml, "Bucket")?
            .into_iter()
            .filter_map(|r| r.get("Name").cloned())
            .collect())
    }

    /// Deletes up to 1000 keys in one request; returns the keys the store reported as failed.
    pub async fn delete_many(&self, keys: &[String]) -> Result<Vec<String>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let body = crate::xml::delete_objects_body(keys).into_bytes();
        let md5 = base64(&Md5::digest(&body));
        let extra = vec![
            ("content-md5".to_string(), md5),
            ("content-type".to_string(), "application/xml".to_string()),
        ];
        let resp = self
            .send(
                reqwest::Method::POST,
                &format!("/{}", self.bucket),
                "delete=",
                &extra,
                Some(body),
            )
            .await?;
        let xml = Self::expect_ok(resp, "DeleteObjects").await?.text().await?;
        Ok(crate::xml::records(&xml, "Error")?
            .into_iter()
            .filter_map(|r| r.get("Key").cloned())
            .collect())
    }
}

async fn read_range(path: &Path, off: u64, len: u64) -> Result<Vec<u8>> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
        let mut f = std::fs::File::open(&path)?;
        f.seek(SeekFrom::Start(off))?;
        let mut buf = vec![0u8; len as usize];
        f.read_exact(&mut buf)?;
        Ok(buf)
    })
    .await?
}

pub fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_deadline_grows_with_the_body() {
        assert_eq!(upload_deadline(0), Duration::from_secs(120));
        // a full part: 1024 s at 64 KiB/s plus the two minutes
        assert_eq!(upload_deadline(PART_SIZE), Duration::from_secs(1144));
    }

    #[test]
    fn base64_known_values() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn host_from_endpoint() {
        let kp = KeyPair {
            access_key: "a".into(),
            secret_key: "b".into(),
        };
        let b = Backend::new(
            "https://s3.eu-luxembourg-2.megas4.com/",
            "r",
            "cache",
            kp.clone(),
        )
        .unwrap();
        assert_eq!(b.host, "s3.eu-luxembourg-2.megas4.com");
        assert_eq!(
            b.object_path("kache/trusted/a b"),
            "/cache/kache/trusted/a%20b"
        );
        assert!(Backend::new("ftp://x", "r", "c", kp).is_err());
    }
}
