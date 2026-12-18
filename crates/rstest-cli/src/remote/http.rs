//! HTTP transport: `http://` / `https://` (build feature `http-cache`).

#[cfg(feature = "http-cache")]
use anyhow::Context;
use anyhow::Result;

use super::Transport;

// ---- HttpTransport: http:// / https:// (feature `http-cache`) ---------------

/// One HTTP response reduced to what the transport needs: status + body. A
/// non-2xx status is data here (e.g. 404 → "no such object"), not an error;
/// only a connect/transport failure surfaces as `Err`.
#[cfg(feature = "http-cache")]
pub struct HttpResp {
    pub status: u16,
    pub body: Vec<u8>,
}

/// GET/PUT/DELETE over HTTP. Behind a trait so `HttpTransport` is unit-testable
/// without a live server; `ureq` lives only in `RealHttpClient`.
#[cfg(feature = "http-cache")]
pub trait HttpClient {
    fn get(&self, url: &str) -> Result<HttpResp>;
    fn put(&self, url: &str, body: &[u8]) -> Result<HttpResp>;
    fn delete(&self, url: &str) -> Result<HttpResp>;
}

/// Shared-cache transport over a plain HTTP(S) endpoint. Reads/writes
/// `<root>/base.json` and `<root>/segments/seg-<id>.json`; **enumeration
/// requires the endpoint to answer `GET <root>/segments/` with a JSON array of
/// names** (filenames or full keys/URLs) — the HTTP listing contract, since
/// bare GET/PUT can't list a collection.
#[cfg(feature = "http-cache")]
pub struct HttpTransport {
    root: String,
    client: Box<dyn HttpClient>,
}

#[cfg(feature = "http-cache")]
impl HttpTransport {
    pub fn new(remote: &str, client: Box<dyn HttpClient>) -> Self {
        Self {
            root: remote.trim_end_matches('/').to_string(),
            client,
        }
    }
    fn base_url(&self) -> String {
        format!("{}/base.json", self.root)
    }
    fn segment_url(&self, id: &str) -> String {
        format!("{}/segments/seg-{id}.json", self.root)
    }
    fn segments_url(&self) -> String {
        format!("{}/segments/", self.root)
    }
}

#[cfg(feature = "http-cache")]
fn is_2xx(status: u16) -> bool {
    (200..300).contains(&status)
}

#[cfg(feature = "http-cache")]
impl Transport for HttpTransport {
    fn list_segment_ids(&self) -> Result<Vec<String>> {
        let url = self.segments_url();
        let r = self.client.get(&url)?;
        if r.status == 404 {
            return Ok(Vec::new());
        }
        if !is_2xx(r.status) {
            anyhow::bail!("listing {url}: HTTP {}", r.status);
        }
        let names: Vec<String> = serde_json::from_slice(&r.body).with_context(|| {
            format!(
                "listing {url}: expected a JSON array of segment names \
                 (the HTTP cache listing contract)"
            )
        })?;
        let mut ids = Vec::new();
        for name in names {
            let base = name.rsplit('/').next().unwrap_or(&name);
            if let Some(id) = base
                .strip_prefix("seg-")
                .and_then(|s| s.strip_suffix(".json"))
            {
                ids.push(id.to_string());
            }
        }
        Ok(ids)
    }
    fn read_segment(&self, id: &str) -> Result<Option<Vec<u8>>> {
        let url = self.segment_url(id);
        let r = self.client.get(&url)?;
        match r.status {
            404 => Ok(None),
            s if is_2xx(s) => Ok(Some(r.body)),
            s => anyhow::bail!("reading {url}: HTTP {s}"),
        }
    }
    fn read_base(&self) -> Result<Option<Vec<u8>>> {
        let url = self.base_url();
        let r = self.client.get(&url)?;
        match r.status {
            404 => Ok(None),
            s if is_2xx(s) => Ok(Some(r.body)),
            s => anyhow::bail!("reading {url}: HTTP {s}"),
        }
    }
    fn write_segment(&self, id: &str, bytes: &[u8]) -> Result<()> {
        let url = self.segment_url(id);
        let r = self.client.put(&url, bytes)?;
        if is_2xx(r.status) {
            Ok(())
        } else {
            anyhow::bail!("writing {url}: HTTP {}", r.status)
        }
    }
    fn write_base(&self, bytes: &[u8]) -> Result<()> {
        let url = self.base_url();
        let r = self.client.put(&url, bytes)?;
        if is_2xx(r.status) {
            Ok(())
        } else {
            anyhow::bail!("writing {url}: HTTP {}", r.status)
        }
    }
    fn delete_segment(&self, id: &str) -> Result<()> {
        let url = self.segment_url(id);
        let r = self.client.delete(&url)?;
        if is_2xx(r.status) || r.status == 404 {
            Ok(())
        } else {
            anyhow::bail!("deleting {url}: HTTP {}", r.status)
        }
    }
}

/// `ureq`-backed client. Bearer auth from `RSTEST_CACHE_REMOTE_TOKEN` (blank =
/// none). Blocking, no async runtime.
#[cfg(feature = "http-cache")]
struct RealHttpClient {
    agent: ureq::Agent,
    auth: Option<String>,
}

#[cfg(feature = "http-cache")]
impl RealHttpClient {
    fn from_env() -> Self {
        let auth = std::env::var("RSTEST_CACHE_REMOTE_TOKEN")
            .ok()
            .filter(|s| !s.is_empty())
            .map(|t| format!("Bearer {t}"));
        // Non-2xx statuses come back as `Ok` so `exec` can fold them into
        // `HttpResp`; only transport failures are `Err`.
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build();
        Self {
            agent: ureq::Agent::new_with_config(config),
            auth,
        }
    }
    fn with_auth<B>(&self, req: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        match &self.auth {
            Some(v) => req.header("Authorization", v),
            None => req,
        }
    }
    /// Read a response (any status) into `HttpResp`. The body reader is
    /// unbounded, matching ureq 2's `into_reader`: cache artifacts can exceed
    /// ureq's 10 MiB `read_to_vec` default.
    fn collect(outcome: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> Result<HttpResp> {
        use std::io::Read;
        let resp = outcome.map_err(|e| anyhow::Error::new(e).context("HTTP request failed"))?;
        let status = resp.status().as_u16();
        let mut buf = Vec::new();
        resp.into_body()
            .into_reader()
            .read_to_end(&mut buf)
            .context("reading HTTP response body")?;
        Ok(HttpResp { status, body: buf })
    }
}

#[cfg(feature = "http-cache")]
impl HttpClient for RealHttpClient {
    fn get(&self, url: &str) -> Result<HttpResp> {
        Self::collect(self.with_auth(self.agent.get(url)).call())
    }
    fn put(&self, url: &str, body: &[u8]) -> Result<HttpResp> {
        Self::collect(self.with_auth(self.agent.put(url)).send(body))
    }
    fn delete(&self, url: &str) -> Result<HttpResp> {
        Self::collect(self.with_auth(self.agent.delete(url)).call())
    }
}

#[cfg(feature = "http-cache")]
pub(super) fn http_transport(remote: &str) -> Result<Box<dyn Transport>> {
    Ok(Box::new(HttpTransport::new(
        remote,
        Box::new(RealHttpClient::from_env()),
    )))
}

#[cfg(not(feature = "http-cache"))]
pub(super) fn http_transport(remote: &str) -> Result<Box<dyn Transport>> {
    anyhow::bail!(
        "cache remote {remote} needs the `http-cache` build feature, \
         which is not compiled into this binary"
    )
}

#[cfg(all(test, feature = "http-cache"))]
mod tests;
