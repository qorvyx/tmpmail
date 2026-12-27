use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread::sleep;
use std::time::Duration;

use reqwest::StatusCode;
use reqwest::blocking::{Client, RequestBuilder, Response};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::error::{Error, Result};
use crate::render::clean_line;

const USER_AGENT: &str = concat!("tmpmail/", env!("CARGO_PKG_VERSION"));
const MAX_RETRIES: u32 = 3;
/// The longest one of those retries waits, in seconds.
const MAX_RETRY_WAIT: u64 = 30;

/// The longest a provider's `Retry-After` is followed, past the request's
/// own retries, by the commands that wait (`wait`, `otp --wait`, `watch`).
pub(crate) const MAX_RETRY_AFTER: Duration = Duration::from_secs(120);

/// Until when each provider (by id) asked, with `Retry-After`, not to be
/// called again, after a rate limit the request's own retries didn't get
/// past.
static RETRY_AFTER: Mutex<Vec<(&'static str, std::time::Instant)>> = Mutex::new(Vec::new());

/// How long `provider`'s last `Retry-After` still asks to wait, at most
/// [`MAX_RETRY_AFTER`]; `None` if it gave none, or it is over.
pub(crate) fn retry_after(provider: &str) -> Option<Duration> {
    let now = std::time::Instant::now();
    RETRY_AFTER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|(p, _)| *p == provider)
        .map(|(_, until)| until.saturating_duration_since(now))
        .filter(|d| !d.is_zero())
        .map(|d| d.min(MAX_RETRY_AFTER))
}

fn record_retry_after(provider: &'static str, wait: Option<Duration>) {
    let mut all = RETRY_AFTER.lock().unwrap_or_else(PoisonError::into_inner);
    all.retain(|(p, _)| *p != provider);
    if let Some(wait) = wait {
        all.push((
            provider,
            std::time::Instant::now() + wait.min(MAX_RETRY_AFTER),
        ));
    }
}

/// Requests sleeping out a rate limit in [`Http::send`]'s own retries (or
/// keeping to a provider's pace, [`pace`]): the
/// provider, when the sleep ends, and whether it is the front end's worker
/// thread that sleeps (see [`mark_worker_thread`]).
type Sleep = (&'static str, std::time::Instant, bool);
static SLEEPING: Mutex<Vec<Sleep>> = Mutex::new(Vec::new());

thread_local! {
    /// Set on the thread that runs a front end's [`crate::watcher::Watcher`].
    static WORKER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Marks this thread as the front end's worker, or as one of the threads it
/// waits for (its parallel domain lookups): the requests a message open
/// waits behind, so their rate-limit sleeps are what [`worker_sleep`]
/// reports.
pub(crate) fn mark_worker_thread() {
    WORKER.with(|w| w.set(true));
}

/// Whether this thread is (or works for) the front end's worker.
pub(crate) fn is_worker_thread() -> bool {
    WORKER.with(std::cell::Cell::get)
}

/// The worker's current rate-limit sleep, if any: the provider and the time
/// left (the longest, if its parallel lookups sleep at once).
pub(crate) fn worker_sleep() -> Option<(&'static str, Duration)> {
    let now = std::time::Instant::now();
    SLEEPING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter(|(_, _, worker)| *worker)
        .map(|(p, until, _)| (*p, until.saturating_duration_since(now)))
        .filter(|(_, d)| !d.is_zero())
        .max_by_key(|(_, d)| *d)
}

/// Every request's rate-limit sleep: its provider and the time left.
#[cfg(test)]
fn sleeps() -> Vec<(&'static str, Duration)> {
    let now = std::time::Instant::now();
    SLEEPING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .map(|(p, until, _)| (*p, until.saturating_duration_since(now)))
        .filter(|(_, d)| !d.is_zero())
        .collect()
}

/// Sleeps `wait`, listed in [`SLEEPING`] meanwhile.
fn sleep_out(provider: &'static str, wait: Duration) {
    let entry = (
        provider,
        std::time::Instant::now() + wait,
        WORKER.with(std::cell::Cell::get),
    );
    SLEEPING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(entry);
    sleep(wait);
    let mut all = SLEEPING.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(i) = all.iter().position(|e| *e == entry) {
        all.swap_remove(i);
    }
}

fn has_retry_after(provider: &str) -> bool {
    RETRY_AFTER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .any(|(p, _)| *p == provider)
}

/// Providers that announce a request limit low enough for normal use to
/// reach it, and the pace kept for them: at most this many requests in
/// any such window, per process. mail.tm sends `ratelimit-policy: 40;
/// w=60` (and answers 429 past it); a little under it leaves room for
/// another tmpmail on the same machine.
fn pace_of(provider: &str) -> Option<(usize, Duration)> {
    match provider {
        // Not in tests: their mock servers set no limit, and many share
        // this process.
        #[cfg(not(test))]
        "mailtm" => Some((32, Duration::from_secs(60))),
        #[cfg(test)]
        "pace-test" => Some((3, Duration::from_millis(600))),
        #[cfg(test)]
        "pace-long" => Some((1, Duration::from_secs(60))),
        _ => None,
    }
}

/// When each paced provider's recent requests were sent.
static SENT: Mutex<Vec<(&'static str, std::collections::VecDeque<std::time::Instant>)>> =
    Mutex::new(Vec::new());

/// The longest [`pace`] sleeps for a request; past it, the request is
/// refused as rate limited instead, with the time to wait recorded like a
/// `Retry-After`, so a `wait` keeps to its own timeout and its other
/// inboxes, and the front ends hold the inbox back.
const MAX_PACE_SLEEP: Duration = Duration::from_secs(3);

/// Waits, if needed (up to [`MAX_PACE_SLEEP`]), until `provider` may be
/// sent another request within its pace ([`pace_of`]), then counts it. The
/// wait is a rate-limit sleep like a 429's (the front ends show it).
fn pace(provider: &'static str) -> Result<()> {
    let Some((max, window)) = pace_of(provider) else {
        return Ok(());
    };
    loop {
        let wait = {
            let mut all = SENT.lock().unwrap_or_else(PoisonError::into_inner);
            let i = match all.iter().position(|(p, _)| *p == provider) {
                Some(i) => i,
                None => {
                    all.push((provider, Default::default()));
                    all.len() - 1
                }
            };
            let sent = &mut all[i].1;
            let now = std::time::Instant::now();
            while sent
                .front()
                .is_some_and(|t| now.duration_since(*t) >= window)
            {
                sent.pop_front();
            }
            if sent.len() < max {
                sent.push_back(now);
                return Ok(());
            }
            window - now.duration_since(sent[0])
        };
        if wait > MAX_PACE_SLEEP {
            record_retry_after(provider, Some(wait));
            return Err(Error::RateLimited {
                provider: provider.to_string(),
            });
        }
        sleep_out(provider, wait);
    }
}

/// A `Retry-After` in seconds (the HTTP-date form isn't read).
fn retry_after_header(resp: &Response) -> Option<u64> {
    resp.headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
}

/// The config's `http_timeout`, 0 while it isn't set.
static CONFIGURED_TIMEOUT: AtomicU64 = AtomicU64::new(0);

/// Sets the request timeout from the config (`TMPMAIL_HTTP_TIMEOUT` still
/// wins). Requests made after this use it.
pub(crate) fn set_timeout(secs: Option<u64>) {
    CONFIGURED_TIMEOUT.store(secs.unwrap_or(0), Ordering::Relaxed);
}

/// Seconds per request: the environment, else the config, else 20.
fn timeout_secs(env: Option<&str>, configured: u64) -> u64 {
    env.and_then(|v| v.parse().ok())
        .filter(|&secs| secs > 0)
        .or((configured > 0).then_some(configured))
        .unwrap_or(crate::config::DEFAULT_HTTP_TIMEOUT)
}

/// One client for the whole process, so polling reuses pooled connections
/// instead of paying a TLS handshake per request. It is built again only if
/// the timeout changes (the desktop app's settings).
fn shared_client() -> Client {
    static CLIENT: Mutex<Option<(Duration, Client)>> = Mutex::new(None);
    let env = std::env::var("TMPMAIL_HTTP_TIMEOUT").ok();
    let secs = timeout_secs(env.as_deref(), CONFIGURED_TIMEOUT.load(Ordering::Relaxed));
    cached(&CLIENT, Duration::from_secs(secs))
}

/// The client in `cache`, built again when `timeout` differs from the one
/// it was built with. Every client has the same settings but the timeout.
fn cached(cache: &Mutex<Option<(Duration, Client)>>, timeout: Duration) -> Client {
    let mut client = cache.lock().unwrap_or_else(PoisonError::into_inner);
    match &*client {
        Some((t, c)) if *t == timeout => c.clone(),
        _ => {
            let c = Client::builder()
                .user_agent(USER_AGENT)
                .timeout(timeout)
                .connect_timeout(Duration::from_secs(10))
                .https_only(!cfg!(test) && std::env::var_os("TMPMAIL_ALLOW_HTTP").is_none())
                .build()
                .expect("HTTP client configuration is valid");
            *client = Some((timeout, c.clone()));
            c
        }
    }
}

/// A client for responses the server keeps open (mail.tm's push stream).
/// Its timeout bounds each read, not the whole response: a request's own
/// `timeout` would end the stream that long after it started, however busy
/// it was.
fn stream_client(idle: Duration) -> Client {
    static CLIENT: Mutex<Option<(Duration, Client)>> = Mutex::new(None);
    cached(&CLIENT, idle)
}

/// Thin wrapper around a blocking client that turns every failure into a typed
/// [`Error`] naming the provider, so a dead backend never surfaces as garbage.
#[derive(Clone)]
pub struct Http {
    provider: &'static str,
    /// Kept within the provider's pace ([`pace_of`]); not for a push
    /// stream, on its own host and limit.
    paced: bool,
    /// Waits out a 429 and asks again; not for a push stream, which would
    /// count as live meanwhile (it closes, and the caller polls instead).
    retries: bool,
}

impl Http {
    pub fn new(provider: &'static str) -> Self {
        Http {
            provider,
            paced: true,
            retries: true,
        }
    }

    /// The same provider's requests, outside its pace (a push stream).
    pub fn unpaced(&self) -> Self {
        Http {
            paced: false,
            ..self.clone()
        }
    }

    /// The same provider's requests, failing at the first 429.
    pub fn no_retries(&self) -> Self {
        Http {
            retries: false,
            ..self.clone()
        }
    }

    /// The shared client (a cheap handle to the same connection pool).
    pub fn client(&self) -> Client {
        shared_client()
    }

    /// A client for a stream that may stay open for hours, with no read
    /// taking longer than `idle` (see [`stream_client`]).
    pub fn stream_client(&self, idle: Duration) -> Client {
        stream_client(idle)
    }

    /// Sends a request, retrying on 429 (honouring Retry-After) and mapping
    /// transport errors and non-2xx statuses to typed errors.
    pub fn send(&self, build: impl Fn() -> RequestBuilder) -> Result<Response> {
        let mut attempt = 0;
        loop {
            if self.paced {
                pace(self.provider)?;
            }
            let resp = build().send().map_err(|e| self.transport_error(e))?;
            let status = resp.status();
            // Asked to stay away for longer than the retries below last (a
            // daily limit): they can't succeed, and some services block an
            // address that keeps asking.
            let hopeless = retry_after_header(&resp)
                .is_some_and(|s| s > MAX_RETRY_WAIT * u64::from(MAX_RETRIES));
            if status == StatusCode::TOO_MANY_REQUESTS
                && self.retries
                && attempt < MAX_RETRIES
                && !hopeless
            {
                attempt += 1;
                let wait = retry_after_header(&resp)
                    .unwrap_or(1 << attempt)
                    .min(MAX_RETRY_WAIT);
                sleep_out(self.provider, Duration::from_secs(wait));
                continue;
            }
            if status == StatusCode::TOO_MANY_REQUESTS {
                record_retry_after(
                    self.provider,
                    retry_after_header(&resp).map(Duration::from_secs),
                );
            }
            if status.is_success() {
                // An old `Retry-After` is over once the provider answers.
                if attempt > 0 || has_retry_after(self.provider) {
                    record_retry_after(self.provider, None);
                }
                return Ok(resp);
            }
            // Only the start is quoted; the rest isn't read.
            let body = read_capped(resp, MAX_ERROR_BODY, 0)
                .map(|(b, _)| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default();
            return Err(self.status_error(status, &body));
        }
    }

    pub fn json<T: DeserializeOwned>(&self, build: impl Fn() -> RequestBuilder) -> Result<T> {
        let resp = self.send(build)?;
        let body = self.capped(resp, MAX_JSON)?;
        let body = String::from_utf8_lossy(&body);
        self.parse(body.strip_prefix('\u{FEFF}').unwrap_or(&body))
    }

    /// A raw message or an attachment, up to [`MAX_BYTES`].
    pub fn bytes(&self, build: impl Fn() -> RequestBuilder) -> Result<Vec<u8>> {
        let resp = self.send(build)?;
        self.capped(resp, MAX_BYTES)
    }

    /// The body, or an error once it passes `limit` bytes (the rest isn't
    /// read): a provider (or anyone between) can't make tmpmail hold
    /// gigabytes.
    fn capped(&self, resp: Response, limit: usize) -> Result<Vec<u8>> {
        let hint = resp.content_length().unwrap_or(0);
        match read_capped(resp, limit, hint) {
            Ok((body, false)) => Ok(body),
            Ok((_, true)) => Err(self.bad(format!(
                "the response is larger than {} MiB, more than any mail needs; not read",
                limit >> 20
            ))),
            Err(e) => Err(Error::Unreachable {
                provider: self.provider.to_string(),
                detail: if timed_out(&e) {
                    "request timed out".to_string()
                } else {
                    root_cause(&e)
                },
            }),
        }
    }

    /// POSTs a GraphQL query and returns its `data`, turning a non-empty
    /// `errors` array into a typed error.
    pub fn graphql(&self, url: &str, query: &str, variables: &Value) -> Result<Value> {
        self.graphql_within(url, query, variables, None, None)
    }

    /// [`Http::graphql`] with its own timeout, for calls the server holds
    /// open, and a bearer token for the `Authorization` header. A
    /// `RATE_LIMIT_EXCEEDED` error (DropMail's 429, inside a 200 answer) is
    /// waited out and retried like a 429 in [`Http::send`]; past the
    /// retries it is [`Error::RateLimited`].
    pub fn graphql_within(
        &self,
        url: &str,
        query: &str,
        variables: &Value,
        timeout: Option<Duration>,
        bearer: Option<&str>,
    ) -> Result<Value> {
        let body = json!({ "query": query, "variables": variables });
        let client = self.client();
        let mut attempt = 0;
        loop {
            let mut v: Value = self.json(|| {
                let mut req = client.post(url).json(&body);
                if let Some(t) = timeout {
                    req = req.timeout(t);
                }
                if let Some(token) = bearer {
                    req = req.bearer_auth(token);
                }
                req
            })?;
            let Some(errors) = v
                .get("errors")
                .and_then(Value::as_array)
                .filter(|e| !e.is_empty())
            else {
                return Ok(v.get_mut("data").map(Value::take).unwrap_or_default());
            };
            let limited = errors.iter().any(|e| {
                e.pointer("/extensions/code").and_then(Value::as_str) == Some("RATE_LIMIT_EXCEEDED")
                    || e.get("message")
                        .and_then(Value::as_str)
                        .is_some_and(|m| m.contains("RATE_LIMIT"))
            });
            // Not inside a push stream's long poll (`timeout`): it
            // returns, and its reconnect backs off, while polling waits.
            if limited && timeout.is_none() && attempt < MAX_RETRIES {
                attempt += 1;
                // Tests don't wait the seconds.
                let wait = if cfg!(test) {
                    Duration::from_millis(10)
                } else {
                    Duration::from_secs(1 << attempt)
                };
                sleep_out(self.provider, wait);
                continue;
            }
            if limited {
                return Err(Error::RateLimited {
                    provider: self.provider.to_string(),
                });
            }
            let msg = errors
                .iter()
                .map(|e| e.get("message").and_then(Value::as_str).unwrap_or_default())
                .collect::<Vec<_>>()
                .join("; ");
            return Err(self.bad(format!("GraphQL error: {msg}")));
        }
    }

    fn parse<T: DeserializeOwned>(&self, body: &str) -> Result<T> {
        serde_json::from_str(body).map_err(|e| {
            let trimmed = body.trim_start();
            let detail = if trimmed.is_empty() {
                "empty body".to_string()
            } else if trimmed.starts_with('<') {
                "got an HTML page instead of JSON, the API may be down or blocked".to_string()
            } else {
                format!("invalid JSON: {e}; body starts with {:?}", snippet(body))
            };
            self.bad(detail)
        })
    }

    pub fn bad(&self, detail: impl Into<String>) -> Error {
        Error::BadResponse {
            provider: self.provider.to_string(),
            // Often quotes the provider's own words: keep escapes out.
            detail: clean_line(&detail.into()),
            status: None,
        }
    }

    pub fn transport_error(&self, e: reqwest::Error) -> Error {
        let detail = if e.is_timeout() {
            "request timed out".to_string()
        } else if e.is_connect() {
            let last = root_cause(&e);
            // Only for a refused or unrouted connection: not a DNS, TLS
            // or proxy failure, which another try wouldn't explain better.
            let best = e
                .url()
                .filter(|_| socket_level(&e))
                .and_then(best_connect_error);
            format!("connection failed: {}", best.unwrap_or(last))
        } else {
            root_cause(&e)
        };
        Error::Unreachable {
            provider: self.provider.to_string(),
            detail,
        }
    }

    fn status_error(&self, status: StatusCode, body: &str) -> Error {
        let provider = self.provider.to_string();
        let code = status.as_u16();
        let detail = format!("HTTP {code}{}", describe_body(body));
        match code {
            401 | 403 => Error::Auth { provider, detail },
            404 => Error::NotFound(format!("{provider}: not found ({detail})")),
            429 => Error::RateLimited { provider },
            500..=599 => Error::Unreachable { provider, detail },
            _ => Error::BadResponse {
                provider,
                detail,
                status: Some(code),
            },
        }
    }
}

/// The most a JSON answer may be: a listing or a message is far smaller,
/// but mail.tm's and Maildrop's raw sources come as JSON, so it holds one
/// of [`MAX_BYTES`] with room for its escaping.
const MAX_JSON: usize = 80 << 20;

/// The most a raw message or an attachment may be: above the providers'
/// own message limits (mail.tm and the big mail services take 25-50 MB).
const MAX_BYTES: usize = 64 << 20;

/// The most of an error answer read, to quote its start.
const MAX_ERROR_BODY: usize = 64 << 10;

/// Reads at most `limit` bytes of `r` (`hint` long, if known), and whether
/// there was more.
fn read_capped(r: impl std::io::Read, limit: usize, hint: u64) -> std::io::Result<(Vec<u8>, bool)> {
    use std::io::Read;
    let mut body = Vec::with_capacity(usize::try_from(hint).unwrap_or(0).min(limit + 1));
    r.take(limit as u64 + 1).read_to_end(&mut body)?;
    let more = body.len() > limit;
    body.truncate(limit);
    Ok((body, more))
}

/// Whether a read of a body failed for the request's timeout. reqwest's
/// blocking reader reports it as an error of kind `Other` wrapping its own
/// timeout error, and `io::Error::source` skips the wrapped error itself, so
/// it is reached through `get_ref` and its chain read from there.
fn timed_out(e: &std::io::Error) -> bool {
    if e.kind() == std::io::ErrorKind::TimedOut {
        return true;
    }
    let mut cur = e
        .get_ref()
        .map(|inner| inner as &(dyn std::error::Error + 'static));
    while let Some(err) = cur {
        if err
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::TimedOut)
            || err
                .downcast_ref::<reqwest::Error>()
                .is_some_and(reqwest::Error::is_timeout)
        {
            return true;
        }
        cur = err.source();
    }
    false
}

/// How long [`best_connect_error`] tries the addresses (all at once).
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// The most addresses it tries.
const MAX_PROBES: usize = 4;
/// How long its answer for a host is kept: a provider that is down is
/// polled again and again.
const PROBE_TTL: Duration = Duration::from_secs(30);

/// Whether a connect error is the socket's own: refused, unreachable,
/// address not available, timed out (an `io::Error` of those kinds in its
/// chain), the case where another address may have said more.
fn socket_level(e: &reqwest::Error) -> bool {
    use std::io::ErrorKind::*;
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(err) = cur {
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            return matches!(
                io.kind(),
                ConnectionRefused
                    | NetworkUnreachable
                    | HostUnreachable
                    | AddrNotAvailable
                    | NetworkDown
                    | TimedOut
            );
        }
        cur = err.source();
    }
    false
}

/// The addresses to probe, at most [`MAX_PROBES`], alternating IPv4 and
/// IPv6 so a host listing many of one family (often IPv6 first) still gets
/// the other probed: the IPv4 error is the telling one on a machine
/// without IPv6.
fn probe_order(addrs: Vec<std::net::SocketAddr>) -> Vec<std::net::SocketAddr> {
    let (mut v4, mut v6): (Vec<_>, Vec<_>) = addrs.into_iter().partition(|a| a.is_ipv4());
    v4.reverse();
    v6.reverse();
    let mut out = Vec::new();
    while out.len() < MAX_PROBES && !(v4.is_empty() && v6.is_empty()) {
        out.extend(v4.pop());
        if out.len() < MAX_PROBES {
            out.extend(v6.pop());
        }
    }
    out
}

/// The most useful reason a connection to `url`'s host failed. reqwest
/// tries each of its addresses but reports only the last attempt's error,
/// often IPv6's "Network is unreachable" on a machine without IPv6 while
/// the server's IPv4 address refuses the connection, which is the real
/// news. So each address (up to [`MAX_PROBES`]) is tried again here and
/// the most telling error kept, with the address. `None` when there is
/// only one address (its error is already the one reported), any of them
/// connects now, or a proxy is set (reqwest connected to the proxy).
fn best_connect_error(url: &reqwest::Url) -> Option<String> {
    use std::net::{TcpStream, ToSocketAddrs};
    static CACHE: Mutex<Vec<(String, std::time::Instant, Option<String>)>> = Mutex::new(Vec::new());
    const PROXIES: &[&str] = &[
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ];
    if PROXIES.iter().any(|v| std::env::var_os(v).is_some()) {
        return None;
    }
    let host = url
        .host_str()?
        .trim_start_matches('[')
        .trim_end_matches(']');
    let port = url.port_or_known_default()?;
    let key = format!("{host}:{port}");
    {
        let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        cache.retain(|(_, at, _)| at.elapsed() < PROBE_TTL);
        if let Some((_, _, best)) = cache.iter().find(|(k, _, _)| *k == key) {
            return best.clone();
        }
    }
    // A failed lookup is cached too (as no better error).
    let addrs: Vec<std::net::SocketAddr> = (host, port)
        .to_socket_addrs()
        .map(|a| probe_order(a.collect()))
        .unwrap_or_default();
    let best = if addrs.len() < 2 {
        None
    } else {
        // All at once, so the whole probe takes at most PROBE_TIMEOUT.
        let results: Vec<_> = std::thread::scope(|s| {
            let tries: Vec<_> = addrs
                .iter()
                .map(|addr| s.spawn(move || TcpStream::connect_timeout(addr, PROBE_TIMEOUT)))
                .collect();
            addrs
                .iter()
                .zip(tries)
                .map(|(addr, t)| (*addr, t.join()))
                .collect()
        });
        let mut errors = Vec::new();
        let mut connected = false;
        for (addr, r) in results {
            match r {
                Ok(Ok(_)) => connected = true,
                Ok(Err(e)) => errors.push((addr, e)),
                Err(_) => {}
            }
        }
        if connected {
            None
        } else {
            most_useful(&errors)
        }
    };
    CACHE.lock().unwrap_or_else(PoisonError::into_inner).push((
        key,
        std::time::Instant::now(),
        best.clone(),
    ));
    best
}

/// The error that says most about why a server can't be reached, with
/// its address: refused (the server is there and says no) first, then a
/// time-out, then anything else, and "unreachable" (this machine has no
/// route, often for IPv6) last.
fn most_useful(errors: &[(std::net::SocketAddr, std::io::Error)]) -> Option<String> {
    use std::io::ErrorKind::*;
    let rank = |e: &std::io::Error| match e.kind() {
        ConnectionRefused => 0,
        TimedOut => 1,
        NetworkUnreachable | HostUnreachable | AddrNotAvailable | NetworkDown => 3,
        _ => 2,
    };
    errors
        .iter()
        .min_by_key(|(_, e)| rank(e))
        .map(|(addr, e)| format!("{e} at {addr}"))
}

fn root_cause(e: &(dyn std::error::Error + 'static)) -> String {
    let mut cur = e;
    while let Some(next) = cur.source() {
        cur = next;
    }
    cur.to_string()
}

fn describe_body(body: &str) -> String {
    let t = body.trim();
    if t.is_empty() || t.starts_with('<') {
        return String::new();
    }
    // Hydra/JSON APIs put a human message in one of these fields.
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(t) {
        for key in ["hydra:description", "detail", "message", "error"] {
            if let Some(s) = v.get(key).and_then(|s| s.as_str()) {
                return format!(": {}", clean_line(s));
            }
        }
    }
    format!(": {}", snippet(t))
}

fn snippet(s: &str) -> String {
    clean_line(&s.chars().take(120).collect::<String>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_take_both_address_families() {
        let v6 = |n: u16| std::net::SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, n], 443));
        let v4 = |n: u8| std::net::SocketAddr::from(([10, 0, 0, n], 443));
        let got = probe_order(vec![v6(1), v6(2), v6(3), v6(4), v4(1), v4(2)]);
        assert_eq!(got.len(), MAX_PROBES);
        assert_eq!(got.iter().filter(|a| a.is_ipv4()).count(), 2, "{got:?}");
        assert_eq!(probe_order(vec![v4(1)]), [v4(1)]);
        assert!(probe_order(Vec::new()).is_empty());
    }

    #[test]
    fn the_most_useful_connect_error_is_reported() {
        use std::io::{Error as IoError, ErrorKind};
        let v6: std::net::SocketAddr = "[2a01:4f9::2]:443".parse().unwrap();
        let v4: std::net::SocketAddr = "135.181.20.167:443".parse().unwrap();
        let errors = vec![
            (v6, IoError::from(ErrorKind::NetworkUnreachable)),
            (v4, IoError::from(ErrorKind::ConnectionRefused)),
        ];
        let best = most_useful(&errors).unwrap();
        assert!(best.contains("refused"), "{best}");
        assert!(best.ends_with(" at 135.181.20.167:443"), "{best}");
        let errors = vec![
            (v4, IoError::from(ErrorKind::NetworkUnreachable)),
            (v6, IoError::from(ErrorKind::TimedOut)),
        ];
        assert!(most_useful(&errors).unwrap().contains("[2a01:4f9::2]:443"));
        assert_eq!(most_useful(&[]), None);
    }

    #[test]
    fn a_single_address_keeps_reqwests_own_error() {
        let url = reqwest::Url::parse("http://127.0.0.1:9/").unwrap();
        assert_eq!(best_connect_error(&url), None);
    }

    #[test]
    fn a_paced_provider_is_kept_under_its_limit() {
        let start = std::time::Instant::now();
        for _ in 0..3 {
            pace("pace-test").unwrap();
        }
        assert!(start.elapsed() < Duration::from_millis(300));
        // The fourth waits for the first to leave the window.
        pace("pace-test").unwrap();
        assert!(start.elapsed() >= Duration::from_millis(600));
        // A long wait isn't slept: refused, with the time recorded.
        pace("pace-long").unwrap();
        let start = std::time::Instant::now();
        assert!(matches!(pace("pace-long"), Err(Error::RateLimited { .. })));
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(retry_after("pace-long").is_some_and(|d| d > Duration::from_secs(50)));
        // Unpaced providers never wait.
        let start = std::time::Instant::now();
        for _ in 0..100 {
            pace("dropmail").unwrap();
        }
        assert!(start.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn a_request_sleeping_out_a_rate_limit_can_be_seen() {
        let mut server = mockito::Server::new();
        // Both made up front: mockito answers with the first one still
        // missing hits, so the 429 once, then the 200.
        let limited = server
            .mock("GET", "/y")
            .with_status(429)
            .with_header("retry-after", "1")
            .expect(1)
            .create();
        let ok = server.mock("GET", "/y").with_status(200).create();
        let url = format!("{}/y", server.url());
        let request = std::thread::spawn(move || {
            let http = Http::new("sleep-test");
            http.send(|| http.client().get(&url)).map(|r| r.status())
        });
        let start = std::time::Instant::now();
        let seen = loop {
            // Other tests may sleep out their own 429s meanwhile.
            if let Some(found) = sleeps().into_iter().find(|(p, _)| *p == "sleep-test") {
                break found.1;
            }
            assert!(start.elapsed() < Duration::from_secs(5), "never seen");
            sleep(Duration::from_millis(20));
        };
        assert!(
            seen <= Duration::from_secs(1) && seen > Duration::ZERO,
            "{seen:?}"
        );
        assert!(request.join().unwrap().unwrap().is_success());
        limited.assert();
        ok.assert();
        assert!(sleeps().iter().all(|(p, _)| *p != "sleep-test"));
    }

    #[test]
    fn only_the_worker_threads_sleep_holds_a_message_back() {
        // Whether `provider`'s listed sleep is tagged as the worker's.
        let tagged = |provider: &str| {
            SLEEPING
                .lock()
                .unwrap()
                .iter()
                .find(|(p, _, _)| *p == provider)
                .map(|(_, _, worker)| *worker)
        };
        let mut server = mockito::Server::new();
        // One 429 then a 200 for each path; mockito answers with the first
        // mock still missing hits.
        let mocks: Vec<_> = ["/w-other", "/w-worker"]
            .iter()
            .flat_map(|path| {
                [
                    server
                        .mock("GET", *path)
                        .with_status(429)
                        .with_header("retry-after", "1")
                        .expect(1)
                        .create(),
                    server
                        .mock("GET", *path)
                        .with_status(200)
                        .expect(1)
                        .create(),
                ]
            })
            .collect();
        let base = server.url();
        let run = |worker: bool| {
            let url = format!("{base}/{}", if worker { "w-worker" } else { "w-other" });
            std::thread::spawn(move || {
                if worker {
                    mark_worker_thread();
                }
                let http = Http::new(if worker { "hold-worker" } else { "hold-other" });
                http.send(|| http.client().get(&url)).map(|r| r.status())
            })
        };
        // A sleep on another thread (push, attachments) holds nothing.
        let other = run(false);
        let start = std::time::Instant::now();
        while !sleeps().iter().any(|(p, _)| *p == "hold-other") {
            assert!(start.elapsed() < Duration::from_secs(5), "never seen");
            sleep(Duration::from_millis(20));
        }
        assert!(tagged("hold-other") == Some(false));
        assert!(other.join().unwrap().unwrap().is_success());
        // The worker's own sleep does, whatever its provider.
        let worker = run(true);
        let start = std::time::Instant::now();
        let seen = loop {
            if tagged("hold-worker") == Some(true) {
                break worker_sleep().expect("a worker sleep");
            }
            assert!(start.elapsed() < Duration::from_secs(5), "never seen");
            sleep(Duration::from_millis(20));
        };
        assert!(
            seen.1 <= Duration::from_secs(1) || seen.0 != "hold-worker",
            "{seen:?}"
        );
        assert!(worker.join().unwrap().unwrap().is_success());
        for m in &mocks {
            m.assert();
        }
    }

    #[test]
    fn a_rate_limit_that_outlasts_the_retries_keeps_its_retry_after() {
        let mut server = mockito::Server::new();
        server
            .mock("GET", "/x")
            .with_status(429)
            .with_header("retry-after", "0")
            .expect(4)
            .create();
        let http = Http::new("retry-test");
        let url = format!("{}/x", server.url());
        let err = http.send(|| http.client().get(&url)).unwrap_err();
        assert!(matches!(err, Error::RateLimited { .. }), "{err}");
        // `Retry-After: 0` asks for no wait.
        assert_eq!(retry_after("retry-test"), None);
        record_retry_after("retry-test", Some(Duration::from_secs(90)));
        let left = retry_after("retry-test").unwrap();
        assert!(left > Duration::from_secs(80) && left <= Duration::from_secs(90));
        // Capped.
        record_retry_after("retry-test", Some(Duration::from_secs(86_400)));
        assert!(retry_after("retry-test").unwrap() <= MAX_RETRY_AFTER);
        record_retry_after("retry-test", None);
        assert_eq!(retry_after("retry-test"), None);
    }

    #[test]
    fn a_rate_limit_longer_than_the_retries_is_not_retried() {
        let mut server = mockito::Server::new();
        let once = server
            .mock("GET", "/x")
            .with_status(429)
            .with_header("retry-after", "3600")
            .expect(1)
            .create();
        let http = Http::new("daily-limit-test");
        let url = format!("{}/x", server.url());
        let err = http.send(|| http.client().get(&url)).unwrap_err();
        assert!(matches!(err, Error::RateLimited { .. }), "{err}");
        assert!(retry_after("daily-limit-test").is_some());
        once.assert();
    }
    use std::io::{BufRead, BufReader, Write};

    /// A server that answers one request with a line every 250 ms for
    /// `lines` lines. Returns its URL.
    fn trickle(lines: usize) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut req = BufReader::new(conn.try_clone().unwrap());
            let mut line = String::new();
            while req.read_line(&mut line).is_ok_and(|n| n > 2) {
                line.clear();
            }
            let _ = conn.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
            );
            for _ in 0..lines {
                if conn.write_all(b":\n").and_then(|()| conn.flush()).is_err() {
                    return;
                }
                sleep(Duration::from_millis(250));
            }
        });
        url
    }

    #[test]
    fn a_stream_outlives_its_idle_bound_while_data_flows() {
        // A client of its own, so the process-wide stream client stays as
        // it is for other tests.
        let idle = Duration::from_secs(1);
        let cache = Mutex::new(None);
        let resp = cached(&cache, idle).get(trickle(12)).send().unwrap();
        // 12 lines over ~3 s, three times the idle bound.
        assert_eq!(BufReader::new(resp).lines().map(Result::unwrap).count(), 12);

        // A request's own timeout cuts the same stream off (what mail.tm's
        // push stream did every 75 s).
        let resp = cached(&cache, idle)
            .get(trickle(12))
            .timeout(idle)
            .send()
            .unwrap();
        assert!(BufReader::new(resp).lines().any(|l| l.is_err()));
    }

    #[test]
    fn the_environment_wins_over_the_config_timeout() {
        assert_eq!(timeout_secs(None, 0), 20);
        assert_eq!(timeout_secs(None, 45), 45);
        assert_eq!(timeout_secs(Some("7"), 45), 7);
        // `Config::load` refuses these; a lib user that skips it gets the
        // config's value, not a timeout of 0.
        assert_eq!(timeout_secs(Some("soon"), 45), 45);
        assert_eq!(timeout_secs(Some("soon"), 0), 20);
        assert_eq!(timeout_secs(Some("0"), 45), 45);
    }

    #[test]
    fn a_body_that_stalls_is_a_timeout() {
        // Review of the security round: reqwest reports a body read's
        // timeout as `Other`, so it was shown as its inner message.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut req = BufReader::new(conn.try_clone().unwrap());
            let mut line = String::new();
            while req.read_line(&mut line).is_ok_and(|n| n > 2) {
                line.clear();
            }
            let _ = conn.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\n{\"a\":");
            let _ = conn.flush();
            // Stalls past the client's timeout, then goes.
            sleep(Duration::from_secs(3));
        });
        let cache = Mutex::new(None);
        let resp = cached(&cache, Duration::from_secs(1))
            .get(url)
            .send()
            .unwrap();
        match Http::new("test").capped(resp, 1000) {
            Err(Error::Unreachable { detail, .. }) => assert_eq!(detail, "request timed out"),
            other => panic!("{other:?}"),
        }
        server.join().unwrap();
    }

    #[test]
    fn bodies_are_read_up_to_a_limit() {
        // Security review A5: no size limit on provider responses.
        let (body, more) = read_capped(std::io::repeat(b'x'), 1000, 0).unwrap();
        assert_eq!((body.len(), more), (1000, true));
        let (body, more) = read_capped(&b"small"[..], 1000, 5).unwrap();
        assert_eq!((body.as_slice(), more), (&b"small"[..], false));
        let (_, more) = read_capped(&[0u8; 1000][..], 1000, u64::MAX).unwrap();
        assert!(!more);
    }
}
