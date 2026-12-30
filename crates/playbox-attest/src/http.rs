//! The network and clock behind attestation, so live checks and saved evidence run the same code. Adapted (Apache-2.0) from https://github.com/nearai/nearai-red-sandbox/blob/d06d403/src/attest/http.rs

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const BODY_LIMIT: usize = 16 * 1024 * 1024;
const AMD_CERTS_KEPT: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

pub trait Http: Send + Sync {
    fn get(&self, url: &str) -> Result<HttpResponse, String>;
    fn post_json(&self, url: &str, body: &[u8]) -> Result<HttpResponse, String>;
}

pub trait Clock: Send + Sync {
    fn now_unix(&self) -> u64;
    fn wait_for_time_advance(&self, _delay: Duration) -> bool {
        false
    }
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_unix(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }

    fn wait_for_time_advance(&self, delay: Duration) -> bool {
        std::thread::sleep(delay);
        true
    }
}

pub struct FixedClock(pub u64);

impl Clock for FixedClock {
    fn now_unix(&self) -> u64 {
        self.0
    }
}

/// Blocking calls over an async client: use from a blocking thread, never a runtime worker. See https://docs.rs/tokio/latest/tokio/runtime/struct.Handle.html#method.block_on
pub struct NetHttp {
    client: reqwest::Client,
    rt: tokio::runtime::Handle,
}

impl NetHttp {
    pub fn new(rt: tokio::runtime::Handle) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| format!("attestation HTTP client: {e}"))?;
        Ok(Self { client, rt })
    }

    fn send(&self, url: &str, req: reqwest::RequestBuilder) -> Result<HttpResponse, String> {
        self.rt.block_on(async {
            let mut resp = req.send().await.map_err(|e| format!("{url}: {e}"))?;
            let status = resp.status().as_u16();
            let headers = resp
                .headers()
                .iter()
                .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
                .collect();
            let mut body = Vec::new();
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| format!("{url}: reading body: {e}"))?
            {
                if body.len() + chunk.len() > BODY_LIMIT {
                    return Err(format!("{url}: response body exceeds {BODY_LIMIT} bytes"));
                }
                body.extend_from_slice(&chunk);
            }
            Ok(HttpResponse {
                status,
                headers,
                body,
            })
        })
    }
}

fn amd_certs() -> &'static Mutex<HashMap<String, HttpResponse>> {
    static CERTS: OnceLock<Mutex<HashMap<String, HttpResponse>>> = OnceLock::new();
    CERTS.get_or_init(Mutex::default)
}

/// A chip's certificate is signed and does not change, and AMD limits how often it may be fetched. The revocation list is never cached. https://www.amd.com/content/dam/amd/en/documents/epyc-technical-docs/specifications/57230.pdf
fn is_amd_chip_cert(url: &str) -> bool {
    url.starts_with(crate::snp::KDS_BASE) && url.contains('?')
}

fn get_amd_cert(
    url: &str,
    get: impl Fn() -> Result<HttpResponse, String>,
    pause: impl Fn(Duration),
) -> Result<HttpResponse, String> {
    if let Some(r) = amd_certs()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(url)
    {
        return Ok(r.clone());
    }
    let mut r = get()?;
    for wait in [5, 10, 20] {
        if r.status != 429 {
            break;
        }
        pause(Duration::from_secs(wait));
        r = get()?;
    }
    if r.status == 200 {
        let mut certs = amd_certs().lock().unwrap_or_else(|e| e.into_inner());
        if certs.len() >= AMD_CERTS_KEPT {
            certs.clear();
        }
        certs.insert(url.to_string(), r.clone());
    }
    Ok(r)
}

impl Http for NetHttp {
    fn get(&self, url: &str) -> Result<HttpResponse, String> {
        let get = || self.send(url, self.client.get(url));
        if is_amd_chip_cert(url) {
            get_amd_cert(url, get, std::thread::sleep)
        } else {
            get()
        }
    }

    fn post_json(&self, url: &str, body: &[u8]) -> Result<HttpResponse, String> {
        let req = self
            .client
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_vec());
        self.send(url, req)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Exchange {
    pub method: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_sha256: Option<String>,
    pub status: u16,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<(String, String)>,
    pub body_b64: String,
}

fn digest(body: &[u8]) -> String {
    hex::encode(Sha256::digest(body))
}

/// Remembers every answer, asks for each URL once, and keeps only the signed certificate-chain headers. See https://api.portal.trustedservices.intel.com/content/documentation.html
pub struct Recorder<'a> {
    inner: &'a dyn Http,
    log: Mutex<Vec<Exchange>>,
    seen: Mutex<HashMap<String, HttpResponse>>,
}

impl<'a> Recorder<'a> {
    pub fn new(inner: &'a dyn Http) -> Self {
        Self {
            inner,
            log: Mutex::new(Vec::new()),
            seen: Mutex::new(HashMap::new()),
        }
    }

    pub fn into_exchanges(self) -> Vec<Exchange> {
        self.log.into_inner().unwrap_or_else(|e| e.into_inner())
    }

    fn keep(&self, method: &str, url: &str, request: Option<&[u8]>, r: &HttpResponse) {
        self.log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Exchange {
                method: method.into(),
                url: url.into(),
                request_sha256: request.map(digest),
                status: r.status,
                headers: r
                    .headers
                    .iter()
                    .filter(|(k, _)| k.to_ascii_lowercase().ends_with("-issuer-chain"))
                    .cloned()
                    .collect(),
                body_b64: STANDARD.encode(&r.body),
            });
    }
}

impl Http for Recorder<'_> {
    fn get(&self, url: &str) -> Result<HttpResponse, String> {
        if let Some(r) = self
            .seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(url)
            .cloned()
        {
            return Ok(r);
        }
        let r = self.inner.get(url)?;
        self.keep("GET", url, None, &r);
        self.seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(url.to_string(), r.clone());
        Ok(r)
    }

    fn post_json(&self, url: &str, body: &[u8]) -> Result<HttpResponse, String> {
        let r = self.inner.post_json(url, body)?;
        self.keep("POST", url, Some(body), &r);
        Ok(r)
    }
}

pub struct Replay<'a>(pub &'a [Exchange]);

impl Replay<'_> {
    fn answer(&self, method: &str, url: &str, body: Option<&[u8]>) -> Result<HttpResponse, String> {
        let want = body.map(digest);
        let e = self
            .0
            .iter()
            .find(|e| e.method == method && e.url == url && e.request_sha256 == want)
            .ok_or_else(|| format!("the saved evidence has no answer for {method} {url}"))?;
        Ok(HttpResponse {
            status: e.status,
            headers: e.headers.clone(),
            body: STANDARD
                .decode(&e.body_b64)
                .map_err(|_| format!("the saved answer for {url} is not base64"))?,
        })
    }
}

impl Http for Replay<'_> {
    fn get(&self, url: &str) -> Result<HttpResponse, String> {
        self.answer("GET", url, None)
    }

    fn post_json(&self, url: &str, body: &[u8]) -> Result<HttpResponse, String> {
        self.answer("POST", url, Some(body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn amd_chip_certificates_are_retried_when_limited_then_fetched_once() {
        let url = "https://kdsintf.amd.com/vcek/v1/Turin/00?blSPL=1";
        assert!(is_amd_chip_cert(url));
        assert!(!is_amd_chip_cert(
            "https://kdsintf.amd.com/vcek/v1/Turin/crl"
        ));
        let (calls, waits) = (RefCell::new(0), RefCell::new(vec![]));
        let get = || {
            *calls.borrow_mut() += 1;
            Ok(HttpResponse {
                status: if *calls.borrow() < 3 { 429 } else { 200 },
                headers: vec![],
                body: vec![1],
            })
        };
        for _ in 0..2 {
            let r = get_amd_cert(url, get, |d| waits.borrow_mut().push(d.as_secs())).unwrap();
            assert_eq!(r.status, 200);
        }
        assert_eq!(*calls.borrow(), 3);
        assert_eq!(*waits.borrow(), [5, 10]);
    }
}
