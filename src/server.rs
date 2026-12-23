//! The S3 endpoint of an edge: the subset the build tools use, path-style.
//!
//! Offered: GetObject, HeadObject (with single ranges), PutObject, multipart uploads, HeadBucket,
//! GetBucketLocation. Never offered: listing (anonymous or not), deletion of objects, presigned
//! URLs, copies. Each client bucket name maps to a key prefix in the one store bucket; the client
//! never sees the prefix.
//!
//! A read is served from the edge's disk; a miss is fetched from the store once (concurrent misses
//! of one key wait for that fetch) and kept. A write is acknowledged once it is complete on the
//! edge's disk and goes to the store in the background (spool). For `aws-chunked` bodies the seed
//! signature (the request's header signature) is verified; the per-chunk signatures are not.

use crate::backend::{Backend, base64};
use crate::config::{Bucket, Config};
use crate::creds::read_key_pair;
use crate::metrics::Metrics;
use crate::readlog::ReadLog;
use crate::sigv4::{self, VerifyError};
use crate::spool::Spool;
use crate::store::{self, Meta, Object, Store};
use crate::xml;
use anyhow::{Context, Result, bail};
use bytes::Bytes;
use futures_util::StreamExt;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::header::{self, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use md5::{Digest as _, Md5};
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use time::OffsetDateTime;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub type Body = UnsyncBoxBody<Bytes, std::io::Error>;

struct Client {
    secret: String,
    read: HashSet<String>,
    write: HashSet<String>,
}

pub struct Edge {
    pub cfg: Arc<Config>,
    pub store: Store,
    pub backend: Backend,
    pub spool: Arc<Spool>,
    pub reads: Arc<ReadLog>,
    pub metrics: Arc<Metrics>,
    clients: HashMap<String, Client>,
    inflight: std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    mpu_dir: PathBuf,
}

impl Edge {
    pub fn new(
        cfg: Arc<Config>,
        store: Store,
        backend: Backend,
        spool: Arc<Spool>,
        reads: Arc<ReadLog>,
        metrics: Arc<Metrics>,
    ) -> Result<Edge> {
        let mut clients = HashMap::new();
        for c in &cfg.credentials {
            let kp = read_key_pair(&c.file)?;
            let write: HashSet<String> = c.write.iter().cloned().collect();
            let read: HashSet<String> = c.read.iter().chain(c.write.iter()).cloned().collect();
            if clients
                .insert(
                    kp.access_key.clone(),
                    Client {
                        secret: kp.secret_key,
                        read,
                        write,
                    },
                )
                .is_some()
            {
                bail!("access key of {} is configured twice", c.file.display());
            }
        }
        let mpu_dir = cfg.spool_dir.join("mpu");
        std::fs::create_dir_all(&mpu_dir)
            .with_context(|| format!("creating {}", mpu_dir.display()))?;
        // Multipart uploads nobody completed within a day are dropped.
        let day_ago = crate::now_unix() - 86400;
        for e in std::fs::read_dir(&mpu_dir)?.flatten() {
            if e.metadata()
                .map(|m| store::mtime(&m) < day_ago)
                .unwrap_or(false)
            {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
        Ok(Edge {
            cfg,
            store,
            backend,
            spool,
            reads,
            metrics,
            clients,
            inflight: Default::default(),
            mpu_dir,
        })
    }
}

fn empty() -> Body {
    Full::new(Bytes::new())
        .map_err(|never| match never {})
        .boxed_unsync()
}

fn full(b: impl Into<Bytes>) -> Body {
    Full::new(b.into())
        .map_err(|never| match never {})
        .boxed_unsync()
}

fn s3_error(status: StatusCode, code: &str, msg: &str, resource: &str) -> Response<Body> {
    let mut r = Response::new(full(xml::error(code, msg, resource)));
    *r.status_mut() = status;
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/xml"),
    );
    r
}

fn denied(resource: &str, why: &str) -> Response<Body> {
    s3_error(StatusCode::FORBIDDEN, "AccessDenied", why, resource)
}

fn hget<'a>(h: &'a [(String, String)], n: &str) -> Option<&'a str> {
    h.iter().find(|(k, _)| k == n).map(|(_, v)| v.as_str())
}

fn parse_query(raw: &str) -> Vec<(String, String)> {
    raw.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (dec(k), dec(v))
        })
        .collect()
}

fn dec(s: &str) -> String {
    percent_decode_str(s).decode_utf8_lossy().into_owned()
}

/// The service function: never fails; internal errors become S3 `InternalError`.
pub async fn handle(
    edge: Arc<Edge>,
    req: Request<Incoming>,
) -> Result<Response<Body>, std::convert::Infallible> {
    let path = req.uri().path().to_string();
    Ok(match route(&edge, req).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(%path, "request failed: {e:#}");
            edge.metrics.add("ccch_request_errors_total", 1.0);
            s3_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalError",
                "internal error",
                &path,
            )
        }
    })
}

async fn route(edge: &Arc<Edge>, req: Request<Incoming>) -> Result<Response<Body>> {
    let method = req.method().clone();
    let raw_path = req.uri().path().to_string();
    let raw_query = req.uri().query().unwrap_or("").to_string();
    let headers: Vec<(String, String)> = req
        .headers()
        .iter()
        .map(|(k, v)| {
            (
                k.as_str().to_ascii_lowercase(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect();
    let query = parse_query(&raw_query);
    let has = |k: &str| query.iter().any(|(a, _)| a == k);
    let qget = |k: &str| query.iter().find(|(a, _)| a == k).map(|(_, v)| v.clone());
    let res = raw_path.as_str();

    if has("X-Amz-Signature") || has("X-Amz-Credential") {
        return Ok(denied(res, "presigned URLs are not accepted"));
    }
    let ident = if hget(&headers, "authorization").is_some() {
        let lookup = |ak: &str| edge.clients.get(ak).map(|c| c.secret.clone());
        match sigv4::verify(
            method.as_str(),
            &raw_path,
            &raw_query,
            &headers,
            OffsetDateTime::now_utc(),
            lookup,
        ) {
            Ok(ak) => Some(ak),
            Err(VerifyError::UnknownKey) => {
                return Ok(s3_error(
                    StatusCode::FORBIDDEN,
                    "InvalidAccessKeyId",
                    "unknown access key",
                    res,
                ));
            }
            Err(VerifyError::TimeSkew) => {
                return Ok(s3_error(
                    StatusCode::FORBIDDEN,
                    "RequestTimeTooSkewed",
                    "request time too far from ours",
                    res,
                ));
            }
            Err(VerifyError::Malformed) => {
                return Ok(s3_error(
                    StatusCode::BAD_REQUEST,
                    "AuthorizationHeaderMalformed",
                    "malformed authorization",
                    res,
                ));
            }
            Err(VerifyError::BadSignature) => {
                return Ok(s3_error(
                    StatusCode::FORBIDDEN,
                    "SignatureDoesNotMatch",
                    "signature does not match",
                    res,
                ));
            }
        }
    } else {
        None
    };

    let decoded = dec(raw_path.trim_start_matches('/'));
    let (bucket_name, key) = match decoded.split_once('/') {
        Some((b, k)) => (b.to_string(), k.to_string()),
        None => (decoded.clone(), String::new()),
    };
    if bucket_name.is_empty() {
        return Ok(denied(res, "listing buckets is not offered"));
    }
    let Some(bucket) = edge.cfg.bucket(&bucket_name).cloned() else {
        return Ok(s3_error(
            StatusCode::NOT_FOUND,
            "NoSuchBucket",
            "no such bucket",
            res,
        ));
    };
    let client = ident.as_ref().and_then(|ak| edge.clients.get(ak));
    let can_read = bucket.anonymous_read || client.is_some_and(|c| c.read.contains(&bucket.name));
    let can_write = client.is_some_and(|c| c.write.contains(&bucket.name));

    match (&method, key.is_empty()) {
        (&Method::GET, true) => {
            if has("location") && can_read {
                let mut r = Response::new(full(xml::location(&edge.cfg.backend.region)));
                r.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/xml"),
                );
                Ok(r)
            } else {
                Ok(denied(res, "listing is not offered"))
            }
        }
        (&Method::HEAD, true) => {
            let mut r = Response::new(empty());
            if !can_read {
                *r.status_mut() = StatusCode::FORBIDDEN;
            }
            Ok(r)
        }
        (&Method::PUT, true) => Ok(if can_write {
            Response::new(empty())
        } else {
            denied(res, "buckets are declared, not created")
        }),
        (&Method::GET, false) | (&Method::HEAD, false) => {
            if !can_read {
                return Ok(denied(res, "no read access"));
            }
            get_object(edge, &bucket, &key, method == Method::HEAD, &headers).await
        }
        (&Method::PUT, false) => {
            if !can_write {
                return Ok(denied(res, "no write access"));
            }
            if hget(&headers, "x-amz-copy-source").is_some() {
                return Ok(s3_error(
                    StatusCode::NOT_IMPLEMENTED,
                    "NotImplemented",
                    "copies are not offered",
                    res,
                ));
            }
            match (qget("uploadId"), qget("partNumber")) {
                (Some(id), Some(n)) => {
                    upload_part(edge, &bucket, &key, &id, &n, req, &headers).await
                }
                _ => put_object(edge, &bucket, &key, req, &headers).await,
            }
        }
        (&Method::POST, false) => {
            if !can_write {
                return Ok(denied(res, "no write access"));
            }
            if has("uploads") {
                create_mpu(edge, &bucket, &key, &headers).await
            } else if let Some(id) = qget("uploadId") {
                complete_mpu(edge, &bucket, &key, &id, req).await
            } else {
                Ok(s3_error(
                    StatusCode::NOT_IMPLEMENTED,
                    "NotImplemented",
                    "not offered",
                    res,
                ))
            }
        }
        (&Method::DELETE, false) => match qget("uploadId") {
            Some(id) if can_write => abort_mpu(edge, &bucket, &key, &id),
            _ => Ok(denied(res, "deleting objects is not offered")),
        },
        _ => Ok(s3_error(
            StatusCode::METHOD_NOT_ALLOWED,
            "MethodNotAllowed",
            "method not allowed",
            res,
        )),
    }
}

/// `Some(Ok((first, last)))` for a satisfiable single range, `Some(Err(()))` for an
/// unsatisfiable one, `None` when the header is absent, malformed or multi-range (serve all).
fn parse_range(h: Option<&str>, size: u64) -> Option<Result<(u64, u64), ()>> {
    let spec = h?.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (a, b) = (a.trim(), b.trim());
    if a.is_empty() {
        let n: u64 = b.parse().ok()?;
        if n == 0 || size == 0 {
            return Some(Err(()));
        }
        return Some(Ok((size - n.min(size), size - 1)));
    }
    let first: u64 = a.parse().ok()?;
    if first >= size {
        return Some(Err(()));
    }
    let last = if b.is_empty() {
        size - 1
    } else {
        b.parse::<u64>().ok()?.min(size - 1)
    };
    if last < first {
        return None;
    }
    Some(Ok((first, last)))
}

fn http_date(unix: i64) -> String {
    let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(unix.max(0) as u64);
    httpdate::fmt_http_date(t)
}

fn file_body(path: &Path, start: u64, len: u64) -> Result<Body> {
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(start))?;
    let reader = tokio::fs::File::from_std(f).take(len);
    let stream =
        tokio_util::io::ReaderStream::with_capacity(reader, 256 * 1024).map(|r| r.map(Frame::data));
    Ok(StreamBody::new(stream).boxed_unsync())
}

async fn get_object(
    edge: &Arc<Edge>,
    bucket: &Bucket,
    key: &str,
    head: bool,
    headers: &[(String, String)],
) -> Result<Response<Body>> {
    let skey = format!("{}{}", bucket.prefix, key);
    let obj = match edge.store.get(bucket.class, &skey)? {
        Some(o) => {
            edge.metrics.add("ccch_hits_total", 1.0);
            o
        }
        None => match fetch(edge, bucket, &skey).await? {
            Some(o) => o,
            None => {
                return Ok(s3_error(
                    StatusCode::NOT_FOUND,
                    "NoSuchKey",
                    "no such key",
                    key,
                ));
            }
        },
    };
    let now = crate::now_unix();
    store::touch(&obj.path);
    edge.reads.record(&skey, now);
    let size = obj.meta.size;
    let (status, start, len) = match parse_range(hget(headers, "range"), size) {
        Some(Err(())) => {
            let mut r = s3_error(
                StatusCode::RANGE_NOT_SATISFIABLE,
                "InvalidRange",
                "range not satisfiable",
                key,
            );
            r.headers_mut().insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{size}"))?,
            );
            return Ok(r);
        }
        Some(Ok((a, b))) => (StatusCode::PARTIAL_CONTENT, a, b - a + 1),
        None => (StatusCode::OK, 0, size),
    };
    let body = if head || len == 0 {
        empty()
    } else {
        file_body(&obj.path, start, len)?
    };
    let mut r = Response::new(body);
    *r.status_mut() = status;
    let h = r.headers_mut();
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    h.insert(
        header::ETAG,
        HeaderValue::from_str(&format!("\"{}\"", obj.meta.etag))?,
    );
    h.insert(
        header::LAST_MODIFIED,
        HeaderValue::from_str(&http_date(obj.meta.written))?,
    );
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    let ct = obj
        .meta
        .content_type
        .as_deref()
        .unwrap_or("application/octet-stream");
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(ct).unwrap_or(HeaderValue::from_static("application/octet-stream")),
    );
    if status == StatusCode::PARTIAL_CONTENT {
        h.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {}-{}/{}", start, start + len - 1, size))?,
        );
    }
    Ok(r)
}

/// A miss: fetch from the store once; concurrent misses of the same key wait for it. A store
/// error counts as a miss for the client (a cache never fails a build).
async fn fetch(edge: &Arc<Edge>, bucket: &Bucket, skey: &str) -> Result<Option<Object>> {
    let lock = {
        let mut m = edge.inflight.lock().expect("inflight lock");
        m.entry(skey.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    };
    let guard = lock.lock().await;
    let result: Result<Option<Object>> = async {
        if let Some(o) = edge.store.get(bucket.class, skey)? {
            return Ok(Some(o));
        }
        let tmp = edge.store.tmp_path();
        match edge.backend.get_to_file(skey, &tmp).await {
            Ok(Some(f)) => {
                let etag = match f.etag {
                    Some(e) if !e.is_empty() => e,
                    _ => hex::encode(md5_file(&tmp)?),
                };
                let meta = Meta {
                    key: skey.to_string(),
                    size: f.size,
                    etag,
                    content_type: f.content_type,
                    sha256: None,
                    written: crate::now_unix(),
                };
                let path = edge.store.commit(bucket.class, &tmp, &meta)?;
                edge.metrics.add("ccch_misses_filled_total", 1.0);
                edge.metrics.add("ccch_fetched_bytes_total", f.size as f64);
                Ok(Some(Object { path, meta }))
            }
            Ok(None) => {
                let _ = std::fs::remove_file(&tmp);
                edge.metrics.add("ccch_misses_total", 1.0);
                Ok(None)
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                tracing::warn!(key = skey, "store fetch failed: {e:#}");
                edge.metrics.add("ccch_store_errors_total", 1.0);
                Ok(None)
            }
        }
    }
    .await;
    drop(guard);
    {
        let mut m = edge.inflight.lock().expect("inflight lock");
        if m.get(skey).is_some_and(|a| Arc::strong_count(a) <= 2) {
            m.remove(skey);
        }
    }
    result
}

fn md5_file(path: &Path) -> Result<[u8; 16]> {
    let mut f = std::fs::File::open(path)?;
    let mut h = Md5::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().into())
}

struct Received {
    path: PathBuf,
    size: u64,
    md5: [u8; 16],
    sha256: [u8; 32],
}

/// Receives a request body into a temporary file of the store, decoding `aws-chunked`, and
/// checks the declared digests. `Err(response)` when the client sent something wrong.
async fn receive_body(
    edge: &Arc<Edge>,
    req: Request<Incoming>,
    headers: &[(String, String)],
) -> Result<Result<Received, Response<Body>>> {
    let payload = hget(headers, "x-amz-content-sha256")
        .unwrap_or("")
        .to_string();
    let chunked = payload.starts_with("STREAMING-")
        || hget(headers, "content-encoding").is_some_and(|e| e.contains("aws-chunked"));
    let raw = edge.store.tmp_path();
    let mut f = tokio::fs::File::create(&raw).await?;
    let mut body = req.into_body();
    let mut md5 = Md5::new();
    let mut sha = Sha256::new();
    let mut size = 0u64;
    while let Some(frame) = body.frame().await {
        let frame = match frame {
            Ok(f) => f,
            Err(e) => {
                let _ = std::fs::remove_file(&raw);
                return Err(e.into());
            }
        };
        if let Ok(data) = frame.into_data() {
            if !chunked {
                md5.update(&data);
                sha2::Digest::update(&mut sha, &data);
            }
            size += data.len() as u64;
            f.write_all(&data).await?;
        }
    }
    f.flush().await?;
    drop(f);
    let (path, size, md5, sha) = if chunked {
        let dec = edge.store.tmp_path();
        let (r, d) = (raw.clone(), dec.clone());
        let decoded = tokio::task::spawn_blocking(move || decode_aws_chunked(&r, &d)).await?;
        let _ = std::fs::remove_file(&raw);
        match decoded {
            Ok((n, m, s)) => (dec, n, m, s),
            Err(e) => {
                let _ = std::fs::remove_file(&dec);
                return Ok(Err(s3_error(
                    StatusCode::BAD_REQUEST,
                    "IncompleteBody",
                    &format!("bad aws-chunked body: {e}"),
                    "",
                )));
            }
        }
    } else {
        (
            raw,
            size,
            md5.finalize().into(),
            sha2::Digest::finalize(sha).into(),
        )
    };
    let fail = |code: &str, msg: &str| {
        let _ = std::fs::remove_file(&path);
        Ok(Err(s3_error(StatusCode::BAD_REQUEST, code, msg, "")))
    };
    if let Some(dl) = hget(headers, "x-amz-decoded-content-length")
        && dl.trim().parse::<u64>().ok() != Some(size)
    {
        return fail(
            "IncompleteBody",
            "body length differs from x-amz-decoded-content-length",
        );
    }
    if payload.len() == 64
        && payload.bytes().all(|b| b.is_ascii_hexdigit())
        && !payload.eq_ignore_ascii_case(&hex::encode(sha))
    {
        return fail(
            "XAmzContentSHA256Mismatch",
            "payload SHA-256 does not match",
        );
    }
    if let Some(cm) = hget(headers, "content-md5")
        && cm.trim() != base64(&md5)
    {
        return fail("BadDigest", "Content-MD5 does not match");
    }
    Ok(Ok(Received {
        path,
        size,
        md5,
        sha256: sha,
    }))
}

/// Decodes an `aws-chunked` body (`<hex size>[;ext]\r\n<data>\r\n ... 0[;ext]\r\n[trailers]\r\n`).
pub fn decode_aws_chunked(src: &Path, dst: &Path) -> Result<(u64, [u8; 16], [u8; 32])> {
    let mut r = BufReader::new(std::fs::File::open(src)?);
    let mut w = BufWriter::new(std::fs::File::create(dst)?);
    let mut md5 = Md5::new();
    let mut sha = Sha256::new();
    let mut total = 0u64;
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let mut line = Vec::new();
        if r.read_until(b'\n', &mut line)? == 0 {
            bail!("body ended before the final chunk");
        }
        let line = String::from_utf8_lossy(&line);
        let size_hex = line
            .trim_end_matches(['\r', '\n'])
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let mut n = u64::from_str_radix(size_hex, 16)
            .with_context(|| format!("bad chunk size {size_hex:?}"))?;
        if n == 0 {
            break; // trailers (checksums) follow; the signature of the request already covered the seed
        }
        while n > 0 {
            let want = n.min(buf.len() as u64) as usize;
            r.read_exact(&mut buf[..want])?;
            md5.update(&buf[..want]);
            sha2::Digest::update(&mut sha, &buf[..want]);
            w.write_all(&buf[..want])?;
            n -= want as u64;
            total += want as u64;
        }
        let mut crlf = [0u8; 2];
        r.read_exact(&mut crlf)?;
        if &crlf != b"\r\n" {
            bail!("chunk not terminated by CRLF");
        }
    }
    w.flush()?;
    Ok((
        total,
        md5.finalize().into(),
        sha2::Digest::finalize(sha).into(),
    ))
}

fn commit_and_spool(
    edge: &Arc<Edge>,
    bucket: &Bucket,
    skey: &str,
    rec: &Received,
    etag: String,
    content_type: Option<String>,
) -> Result<()> {
    let meta = Meta {
        key: skey.to_string(),
        size: rec.size,
        etag,
        content_type,
        sha256: Some(hex::encode(rec.sha256)),
        written: crate::now_unix(),
    };
    edge.store.commit(bucket.class, &rec.path, &meta)?;
    if edge.cfg.uploads.enabled {
        edge.spool.enqueue(&edge.store, skey, bucket.class)?;
    }
    edge.metrics.add("ccch_puts_total", 1.0);
    edge.metrics.add("ccch_put_bytes_total", rec.size as f64);
    Ok(())
}

async fn put_object(
    edge: &Arc<Edge>,
    bucket: &Bucket,
    key: &str,
    req: Request<Incoming>,
    headers: &[(String, String)],
) -> Result<Response<Body>> {
    let skey = format!("{}{}", bucket.prefix, key);
    let rec = match receive_body(edge, req, headers).await? {
        Ok(r) => r,
        Err(resp) => return Ok(resp),
    };
    let etag = hex::encode(rec.md5);
    let ct = hget(headers, "content-type").map(String::from);
    commit_and_spool(edge, bucket, &skey, &rec, etag.clone(), ct)?;
    let mut r = Response::new(empty());
    r.headers_mut()
        .insert(header::ETAG, HeaderValue::from_str(&format!("\"{etag}\""))?);
    Ok(r)
}

#[derive(Serialize, Deserialize)]
struct MpuTarget {
    bucket: String,
    key: String,
    content_type: Option<String>,
}

fn mpu_dir(edge: &Edge, id: &str) -> Option<PathBuf> {
    (id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())).then(|| edge.mpu_dir.join(id))
}

fn mpu_target(dir: &Path, bucket: &Bucket, key: &str) -> Option<MpuTarget> {
    let t: MpuTarget =
        serde_json::from_slice(&std::fs::read(dir.join("target.json")).ok()?).ok()?;
    (t.bucket == bucket.name && t.key == key).then_some(t)
}

async fn create_mpu(
    edge: &Arc<Edge>,
    bucket: &Bucket,
    key: &str,
    headers: &[(String, String)],
) -> Result<Response<Body>> {
    let id = hex::encode(rand::random::<[u8; 16]>());
    let dir = edge.mpu_dir.join(&id);
    std::fs::create_dir_all(&dir)?;
    let t = MpuTarget {
        bucket: bucket.name.clone(),
        key: key.to_string(),
        content_type: hget(headers, "content-type").map(String::from),
    };
    std::fs::write(dir.join("target.json"), serde_json::to_vec(&t)?)?;
    let mut r = Response::new(full(xml::initiate_multipart(&bucket.name, key, &id)));
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/xml"),
    );
    Ok(r)
}

async fn upload_part(
    edge: &Arc<Edge>,
    bucket: &Bucket,
    key: &str,
    id: &str,
    part: &str,
    req: Request<Incoming>,
    headers: &[(String, String)],
) -> Result<Response<Body>> {
    let Some(dir) = mpu_dir(edge, id).filter(|d| mpu_target(d, bucket, key).is_some()) else {
        return Ok(s3_error(
            StatusCode::NOT_FOUND,
            "NoSuchUpload",
            "no such upload",
            key,
        ));
    };
    let n: u32 = match part.parse() {
        Ok(n) if (1..=10000).contains(&n) => n,
        _ => {
            return Ok(s3_error(
                StatusCode::BAD_REQUEST,
                "InvalidArgument",
                "part number must be 1..10000",
                key,
            ));
        }
    };
    let rec = match receive_body(edge, req, headers).await? {
        Ok(r) => r,
        Err(resp) => return Ok(resp),
    };
    std::fs::rename(&rec.path, dir.join(format!("part-{n:05}")))?;
    let etag = hex::encode(rec.md5);
    std::fs::write(dir.join(format!("part-{n:05}.md5")), &etag)?;
    let mut r = Response::new(empty());
    r.headers_mut()
        .insert(header::ETAG, HeaderValue::from_str(&format!("\"{etag}\""))?);
    Ok(r)
}

async fn complete_mpu(
    edge: &Arc<Edge>,
    bucket: &Bucket,
    key: &str,
    id: &str,
    req: Request<Incoming>,
) -> Result<Response<Body>> {
    let Some(dir) = mpu_dir(edge, id) else {
        return Ok(s3_error(
            StatusCode::NOT_FOUND,
            "NoSuchUpload",
            "no such upload",
            key,
        ));
    };
    let Some(target) = mpu_target(&dir, bucket, key) else {
        return Ok(s3_error(
            StatusCode::NOT_FOUND,
            "NoSuchUpload",
            "no such upload",
            key,
        ));
    };
    let body = req.into_body().collect().await?.to_bytes();
    let mut parts = match xml::parse_complete_parts(&String::from_utf8_lossy(&body)) {
        Ok(p) if !p.is_empty() => p,
        _ => {
            return Ok(s3_error(
                StatusCode::BAD_REQUEST,
                "MalformedXML",
                "no parts",
                key,
            ));
        }
    };
    parts.sort_by_key(|p| p.0);
    let tmp = edge.store.tmp_path();
    let (dir2, tmp2, parts2) = (dir.clone(), tmp.clone(), parts.clone());
    let assembled =
        tokio::task::spawn_blocking(move || -> Result<std::result::Result<Received, String>> {
            let mut w = BufWriter::new(std::fs::File::create(&tmp2)?);
            let mut md5 = Md5::new();
            let mut sha = Sha256::new();
            let mut md5s = Vec::new();
            let mut size = 0u64;
            let mut buf = vec![0u8; 256 * 1024];
            for (n, etag) in &parts2 {
                let want = std::fs::read_to_string(dir2.join(format!("part-{n:05}.md5")))
                    .unwrap_or_default();
                if want.is_empty() || (!etag.is_empty() && want != *etag) {
                    return Ok(Err(format!("part {n} is missing or its ETag differs")));
                }
                md5s.extend(hex::decode(&want)?);
                let mut f = std::fs::File::open(dir2.join(format!("part-{n:05}")))?;
                loop {
                    let k = f.read(&mut buf)?;
                    if k == 0 {
                        break;
                    }
                    md5.update(&buf[..k]);
                    sha2::Digest::update(&mut sha, &buf[..k]);
                    w.write_all(&buf[..k])?;
                    size += k as u64;
                }
            }
            w.flush()?;
            let _ = md5;
            let multipart_md5: [u8; 16] = Md5::digest(&md5s).into();
            Ok(Ok(Received {
                path: tmp2,
                size,
                md5: multipart_md5,
                sha256: sha2::Digest::finalize(sha).into(),
            }))
        })
        .await??;
    let rec = match assembled {
        Ok(r) => r,
        Err(msg) => {
            let _ = std::fs::remove_file(&tmp);
            return Ok(s3_error(StatusCode::BAD_REQUEST, "InvalidPart", &msg, key));
        }
    };
    let etag = format!("{}-{}", hex::encode(rec.md5), parts.len());
    let skey = format!("{}{}", bucket.prefix, key);
    commit_and_spool(edge, bucket, &skey, &rec, etag.clone(), target.content_type)?;
    let _ = std::fs::remove_dir_all(&dir);
    let mut r = Response::new(full(xml::complete_multipart(&bucket.name, key, &etag)));
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/xml"),
    );
    Ok(r)
}

fn abort_mpu(edge: &Arc<Edge>, bucket: &Bucket, key: &str, id: &str) -> Result<Response<Body>> {
    if let Some(dir) = mpu_dir(edge, id)
        && mpu_target(&dir, bucket, key).is_some()
    {
        let _ = std::fs::remove_dir_all(&dir);
    }
    let mut r = Response::new(empty());
    *r.status_mut() = StatusCode::NO_CONTENT;
    Ok(r)
}

/// Accepts connections on every configured address until the process ends.
pub async fn serve(edge: Arc<Edge>) -> Result<()> {
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    let mut tasks = Vec::new();
    for addr in edge.cfg.listen.clone() {
        let listener = tokio::net::TcpListener::bind(&addr)
            .await
            .with_context(|| format!("binding {addr}"))?;
        tracing::info!(%addr, "listening");
        let edge = edge.clone();
        tasks.push(tokio::spawn(async move {
            loop {
                let (stream, _) = match listener.accept().await {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::warn!("accept failed: {e}");
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        continue;
                    }
                };
                // An answer's headers and body leave in separate writes. With Nagle's algorithm the
                // body of a small object waits for the client's delayed acknowledgement (41 ms).
                if let Err(e) = stream.set_nodelay(true) {
                    tracing::debug!("TCP_NODELAY not set: {e}");
                }
                let edge = edge.clone();
                tokio::spawn(async move {
                    let svc = service_fn(move |req| handle(edge.clone(), req));
                    if let Err(e) = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await
                    {
                        tracing::debug!("connection ended: {e}");
                    }
                });
            }
        }));
    }
    if let Some(t) = tasks.into_iter().next() {
        t.await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::class::Class;
    use crate::creds::KeyPair;

    /// A small object on a kept connection is answered at once. Its headers and its body leave in
    /// two writes, so without TCP_NODELAY the body waits for the client's delayed acknowledgement:
    /// about 41 ms per request on loopback.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn small_objects_on_a_kept_connection_are_not_delayed() {
        let d = tempfile::tempdir().unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let addr = format!("127.0.0.1:{port}");
        let cfg: Arc<Config> = Arc::new(
            toml::from_str(&format!(
                r#"
edge_id = "test"
listen = ["{addr}"]
store_dir = "{root}/store"
spool_dir = "{root}/spool"
[backend]
endpoint = "http://127.0.0.1:9"
region = "r"
bucket = "b"
credentials_file = "unused"
[barrier]
relative = 0.05
absolute_gib = 100.0
[[bucket]]
name = "nix"
prefix = "nix/"
class = "nix"
anonymous_read = true
"#,
                root = d.path().display()
            ))
            .unwrap(),
        );
        let store = Store::open_root(&cfg.store_dir).unwrap();
        let body = vec![7u8; 20_000];
        let tmp = d.path().join("object");
        std::fs::write(&tmp, &body).unwrap();
        let meta = store::Meta {
            key: "nix/small".into(),
            size: body.len() as u64,
            etag: "x".into(),
            content_type: None,
            sha256: None,
            written: crate::now_unix(),
        };
        store.commit(Class::Nix, &tmp, &meta).unwrap();
        let kp = KeyPair {
            access_key: "a".into(),
            secret_key: "s".into(),
        };
        let edge = Edge::new(
            cfg.clone(),
            store.clone(),
            Backend::new("http://127.0.0.1:9", "r", "b", kp).unwrap(),
            Arc::new(Spool::open(&cfg.spool_dir, &store).unwrap()),
            Arc::new(ReadLog::open("test", &cfg.spool_dir).unwrap()),
            Arc::new(Metrics::new(None)),
        )
        .unwrap();
        tokio::spawn(serve(Arc::new(edge)));

        let mut times = tokio::task::spawn_blocking(move || {
            use std::io::{BufRead, BufReader, Read, Write};
            let start = std::time::Instant::now();
            let stream = loop {
                match std::net::TcpStream::connect(&addr) {
                    Ok(s) => break s,
                    Err(e) => assert!(start.elapsed().as_secs() < 10, "no server: {e}"),
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            };
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut stream = stream;
            (0..60)
                .map(|_| {
                    let t = std::time::Instant::now();
                    stream
                        .write_all(b"GET /nix/small HTTP/1.1\r\nHost: x\r\n\r\n")
                        .unwrap();
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    assert!(line.starts_with("HTTP/1.1 200"), "{line}");
                    while line != "\r\n" {
                        line.clear();
                        reader.read_line(&mut line).unwrap();
                    }
                    let mut got = vec![0; 20_000];
                    reader.read_exact(&mut got).unwrap();
                    t.elapsed()
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap();
        times.sort();
        let median = times[times.len() / 2];
        eprintln!("median time of a 20 kB answer: {median:?}");
        assert!(median.as_millis() < 20, "median {median:?}");
    }

    #[test]
    fn ranges() {
        assert_eq!(parse_range(Some("bytes=0-9"), 100), Some(Ok((0, 9))));
        assert_eq!(parse_range(Some("bytes=90-"), 100), Some(Ok((90, 99))));
        assert_eq!(parse_range(Some("bytes=-10"), 100), Some(Ok((90, 99))));
        assert_eq!(parse_range(Some("bytes=95-200"), 100), Some(Ok((95, 99))));
        assert_eq!(parse_range(Some("bytes=100-"), 100), Some(Err(())));
        assert_eq!(parse_range(Some("bytes=0-1,5-6"), 100), None);
        assert_eq!(parse_range(Some("items=0-1"), 100), None);
        assert_eq!(parse_range(None, 100), None);
    }

    #[test]
    fn aws_chunked_decoding() {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("raw");
        let dst = d.path().join("dec");
        std::fs::write(&src, b"5;chunk-signature=abc\r\nhello\r\n6;chunk-signature=def\r\n world\r\n0;chunk-signature=x\r\nx-amz-checksum-crc32:AAAA\r\n\r\n").unwrap();
        let (n, md5, _) = decode_aws_chunked(&src, &dst).unwrap();
        assert_eq!(n, 11);
        assert_eq!(std::fs::read(&dst).unwrap(), b"hello world");
        assert_eq!(hex::encode(md5), hex::encode(Md5::digest(b"hello world")));
        std::fs::write(&src, b"5\r\nhel").unwrap();
        assert!(decode_aws_chunked(&src, &dst).is_err());
    }

    #[test]
    fn query_parsing() {
        let q = parse_query("uploads&uploadId=a%2Bb&partNumber=3");
        assert_eq!(
            q,
            vec![
                ("uploads".into(), "".into()),
                ("uploadId".into(), "a+b".into()),
                ("partNumber".into(), "3".into())
            ]
        );
    }
}
