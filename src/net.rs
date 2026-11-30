use std::fmt;
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::Value;
use ureq::Body;
use ureq::http::Response;

const TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const USER_AGENT: &str = concat!("ani-gui/", env!("CARGO_PKG_VERSION"));

static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .max_idle_connections(32)
        .max_idle_connections_per_host(12)
        .user_agent(USER_AGENT)
        .build()
        .into()
});

static RAW_AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .max_idle_connections(32)
        .max_idle_connections_per_host(12)
        .user_agent(USER_AGENT)
        .http_status_as_error(false)
        .build()
        .into()
});

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Headers {
    pub retry_after: Option<String>,
    pub cache: Option<String>,
}

/// Returned inside an `anyhow::Error` when a server responds with HTTP 429.
#[derive(Clone, Debug)]
pub struct RateLimited {
    pub retry_after: Option<String>,
}

impl fmt::Display for RateLimited {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.retry_after {
            Some(v) => write!(f, "HTTP 429 (retry after {v})"),
            None => f.write_str("HTTP 429 (rate limited)"),
        }
    }
}

impl std::error::Error for RateLimited {}

fn extract_headers(resp: &Response<Body>) -> Headers {
    let get = |name: &str| {
        resp.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    Headers {
        retry_after: get("x-ratelimit-retry-after").or_else(|| get("retry-after")),
        cache: get("x-cache"),
    }
}

/// POSTs `body` as JSON and decodes the JSON response. Non-2xx statuses are
/// errors. A `User-Agent` entry in `headers` replaces the default one.
pub fn post_json(url: &str, body: &Value, headers: &[(&str, &str)]) -> Result<Value> {
    let mut req = AGENT.post(url).header("Accept", "application/json");
    for &(name, value) in headers {
        req = req.header(name, value);
    }
    req.send_json(body)
        .with_context(|| format!("POST {url}"))?
        .body_mut()
        .read_json()
        .with_context(|| format!("decoding JSON from {url}"))
}

pub fn get_bytes(url: &str, headers: &[(&str, &str)]) -> Result<Vec<u8>> {
    let mut req = AGENT.get(url);
    for &(name, value) in headers {
        req = req.header(name, value);
    }
    req.call()
        .with_context(|| format!("GET {url}"))?
        .body_mut()
        .read_to_vec()
        .with_context(|| format!("reading body of {url}"))
}

/// GETs `url`, decodes JSON, and returns `X-RateLimit-Retry-After` / `Retry-After`
/// and `X-Cache` headers if present. HTTP 429 returns `RateLimited` inside the error.
pub fn get_json_with_headers(url: &str, headers: &[(&str, &str)]) -> Result<(Value, Headers)> {
    let mut req = RAW_AGENT.get(url).header("Accept", "application/json");
    for &(name, value) in headers {
        req = req.header(name, value);
    }
    let mut resp = req.call().with_context(|| format!("GET {url}"))?;
    let status = resp.status().as_u16();
    let parsed_headers = extract_headers(&resp);
    if status == 429 {
        return Err(anyhow::Error::new(RateLimited {
            retry_after: parsed_headers.retry_after,
        })
        .context(format!("GET {url}")));
    }
    if !(200..300).contains(&status) {
        bail!("GET {url}: HTTP {status}");
    }
    let value: Value = resp
        .body_mut()
        .read_json()
        .with_context(|| format!("decoding JSON from {url}"))?;
    Ok((value, parsed_headers))
}

/// GETs `url` and decodes JSON, returning `Ok(None)` on HTTP 404/204 or an
/// empty body. Other non-2xx statuses are errors (HTTP 429 returns
/// [`RateLimited`]).
pub fn get_json_optional(url: &str, headers: &[(&str, &str)]) -> Result<Option<Value>> {
    let mut req = RAW_AGENT.get(url).header("Accept", "application/json");
    for &(name, value) in headers {
        req = req.header(name, value);
    }
    let mut resp = req.call().with_context(|| format!("GET {url}"))?;
    let status = resp.status().as_u16();
    if status == 404 || status == 204 {
        return Ok(None);
    }
    if status == 429 {
        let parsed_headers = extract_headers(&resp);
        return Err(anyhow::Error::new(RateLimited {
            retry_after: parsed_headers.retry_after,
        })
        .context(format!("GET {url}")));
    }
    if !(200..300).contains(&status) {
        bail!("GET {url}: HTTP {status}");
    }
    let text = resp
        .body_mut()
        .read_to_string()
        .with_context(|| format!("reading body of {url}"))?;
    if text.trim().is_empty() {
        return Ok(None);
    }
    let value: Value =
        serde_json::from_str(&text).with_context(|| format!("decoding JSON from {url}"))?;
    Ok(Some(value))
}

/// GETs `url` as bytes and returns `X-RateLimit-Retry-After` / `Retry-After`
/// and `X-Cache` headers if present.
pub fn get_bytes_with_headers(url: &str, headers: &[(&str, &str)]) -> Result<(Vec<u8>, Headers)> {
    let mut req = RAW_AGENT.get(url);
    for &(name, value) in headers {
        req = req.header(name, value);
    }
    let mut resp = req.call().with_context(|| format!("GET {url}"))?;
    let status = resp.status().as_u16();
    let parsed_headers = extract_headers(&resp);
    if status == 429 {
        return Err(anyhow::Error::new(RateLimited {
            retry_after: parsed_headers.retry_after,
        })
        .context(format!("GET {url}")));
    }
    if !(200..300).contains(&status) {
        bail!("GET {url}: HTTP {status}");
    }
    let bytes = resp
        .body_mut()
        .read_to_vec()
        .with_context(|| format!("reading body of {url}"))?;
    Ok((bytes, parsed_headers))
}
