use crate::Provider;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};

/// Shared stop button.
#[derive(Clone, Debug, Default)]
pub struct Cancel(Arc<AtomicBool>, Option<Arc<Cancel>>);

impl Cancel {
    /// A button for one part of the work. The big button stops that part too.
    pub fn part(&self) -> Cancel {
        Cancel(Default::default(), Some(Arc::new(self.clone())))
    }
    pub fn stop(&self) {
        self.0.store(true, Ordering::SeqCst)
    }
    pub fn reset(&self) {
        self.0.store(false, Ordering::SeqCst)
    }
    pub fn is_stopped(&self) -> bool {
        self.0.load(Ordering::SeqCst) || self.1.as_ref().is_some_and(|c| c.is_stopped())
    }
    pub fn check(&self) -> Result<(), Error> {
        if self.is_stopped() { Err(Error::new(ErrorKind::Cancelled, "stopped")) } else { Ok(()) }
    }
    pub fn sleep(&self, d: Duration) -> Result<(), Error> {
        let end = Instant::now() + d;
        while Instant::now() < end {
            self.check()?;
            std::thread::sleep(Duration::from_millis(40).min(d));
        }
        self.check()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    Cancelled,
    Network,
    Busy,
    Auth,
    Credit,
    TooLong,
    Refused,
    Invalid,
}

#[derive(Clone, Debug)]
pub struct Error {
    pub kind: ErrorKind,
    pub message: String,
    pub retry_after: Option<u64>,
    /// The server's own name for the problem, and the request field at fault.
    pub code: String,
    pub field: String,
    /// The HTTP status. 0 when the problem came up later, in the middle of the answer.
    pub status: u16,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for Error {}

impl Error {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Error {
            kind,
            message: message.into(),
            retry_after: None,
            code: String::new(),
            field: String::new(),
            status: 0,
        }
    }

    pub fn can_retry(&self) -> bool {
        matches!(self.kind, ErrorKind::Network | ErrorKind::Busy)
    }

    /// Builds an error from a message inside an answer that began well. Some servers put the status they
    /// would have sent into the code.
    pub fn in_stream(body: &str) -> Self {
        let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        let e = v.get("error").unwrap_or(&v);
        let number = |x: &Value| x.as_u64().or_else(|| x.as_str()?.parse().ok());
        let status = [&e["code"], &e["status"]].into_iter().find_map(number);
        let status = status.filter(|s| (400..600).contains(s)).unwrap_or(200);
        Error { status: 0, ..Self::from_response(status as u16, body) }
    }

    /// Builds an error from an HTTP status and an error body.
    pub fn from_response(status: u16, body: &str) -> Self {
        let mut v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        // Google wraps it in a list.
        if let Some(first) = v.as_array_mut().and_then(|a| a.pop()) {
            v = first;
        }
        let e = v.get("error").unwrap_or(&v);
        // OpenAI puts the reason a ChatGPT plan cannot be used in `code`.
        let plan = e["code"].as_str().filter(|c| c.starts_with("subscription_sharing_"));
        let ty = plan.or(e["type"].as_str()).or(e["code"].as_str()).unwrap_or("");
        let message = e["message"]
            .as_str()
            .or(e.as_str())
            .or(e["detail"].as_str())
            .map(str::to_string)
            .unwrap_or_else(|| format!("the server answered with status {status}"));
        // The name of the problem can be in either field, and some servers only say it in words.
        let names = ["type", "code", "status"].map(|k| e[k].as_str().unwrap_or("").to_lowercase());
        let lower = message.to_lowercase();
        // A limit for the answer alone does not get better with a shorter conversation.
        let answer = lower.contains("max_") && lower.contains("too large") && !lower.contains("input");
        let too_long = status != 429
            && !answer
            && (status == 413
                || names.iter().any(|n| n.contains("context_length") || n.contains("exceed_context"))
                || names[0] == "request_too_large"
                || [
                    "context length",
                    "context_length",
                    "context window",
                    "context size",
                    "context limit",
                    "maximum context",
                    "maximum prompt length",
                    "prompt is too long",
                    "input is too long",
                    "too many tokens",
                    "exceeds the maximum number of tokens",
                    "reduce the length of the messages",
                ]
                .iter()
                .any(|s| lower.contains(s)));
        let kind = match (status, ty) {
            _ if too_long => ErrorKind::TooLong,
            (_, "insufficient_credit" | "spend_limit_reached" | "insufficient_quota") => ErrorKind::Credit,
            (_, "subscription_sharing_usage_limit_exceeded") => ErrorKind::Credit,
            (_, "subscription_sharing_user_not_eligible" | "subscription_sharing_route_not_supported") => {
                ErrorKind::Refused
            }
            (_, "subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable") => {
                ErrorKind::Busy
            }
            (402, _) => ErrorKind::Credit,
            (401, _) => ErrorKind::Auth,
            (403, _) => ErrorKind::Refused,
            (408 | 409 | 429 | 500..=599, _) => ErrorKind::Busy,
            (
                _,
                "model_unavailable"
                | "model_starting"
                | "model_busy"
                | "rate_limited"
                | "upstream_error"
                | "overloaded_error"
                | "api_error"
                | "rate_limit_error"
                | "rate_limit_exceeded"
                | "server_error"
                | "internal_server_error"
                | "server_is_overloaded"
                | "slow_down",
            ) => ErrorKind::Busy,
            _ => ErrorKind::Invalid,
        };
        Error {
            kind,
            message,
            retry_after: e["retry_after_s"].as_u64(),
            code: ty.into(),
            field: e["field"].as_str().unwrap_or("").into(),
            status,
        }
    }

    /// Turns a server's answer into advice. TensorFactory's codes are stable, so its texts are written here.
    pub(crate) fn cleaned(mut self, p: &Provider) -> Self {
        if p.is_tensorfactory() && !self.code.is_empty() {
            self.message = match (self.kind, self.code.as_str()) {
                (ErrorKind::TooLong, _) => "The conversation is too long for this model.".into(),
                (_, "rate_limited") => "Too many requests right now.".into(),
                (_, "model_starting") => "The model is starting up.".into(),
                (ErrorKind::Busy, _) => "This model is busy or unavailable right now.".into(),
                (_, "real_person") => {
                    "TensorFactory does not make or edit media of real, identifiable people.".into()
                }
                (_, "terms_not_accepted") => {
                    "This model needs you to accept its terms at https://tensorfactory.ai first.".into()
                }
                (_, "region_not_supported") => "This model is not offered in your country.".into(),
                (_, "spend_limit_reached") => "You reached your monthly spending limit.".into(),
                (ErrorKind::Credit, _) => "Your TensorFactory credit does not cover this.".into(),
                (_, "model_not_found" | "not_available") => {
                    "This model is not available. See `touchdown models`.".into()
                }
                (_, code) if self.field.is_empty() => format!("TensorFactory refused the request ({code})."),
                (_, code) => format!("TensorFactory refused the request ({code}: {}).", self.field),
            };
        }
        match self.code.as_str() {
            "subscription_sharing_usage_limit_exceeded" => {
                self.message = "You reached the limit of your ChatGPT plan. See https://chatgpt.com/settings/usage, or switch with /model.".into();
            }
            "subscription_sharing_user_not_eligible" => {
                self.message = "This ChatGPT account cannot be used in other programs.".into();
            }
            _ => {}
        }
        match self.kind {
            ErrorKind::Auth if p.id == "chatgpt" => {
                self.message = "Your ChatGPT sign-in was not accepted. Run `touchdown login chatgpt`.".into();
            }
            ErrorKind::Auth => {
                self.message =
                    format!("{} did not accept the API key. Run `touchdown login {}`.", p.id, p.id);
            }
            ErrorKind::Credit if p.is_tensorfactory() => {
                self.message += " Add credit at https://tensorfactory.ai/billing";
            }
            _ => {}
        }
        self
    }
}

/// Does not follow redirects by itself: ureq would hand key headers such as `x-api-key` to the new place.
pub(crate) fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .timeout_connect(Some(Duration::from_secs(20)))
            .user_agent(concat!("touchdown/", env!("CARGO_PKG_VERSION")))
            .build()
            .into()
    })
}

/// Whether `url` is on the server and under the path of `base`. `https://a.com.b.net` is not `https://a.com`.
fn is_under(url: &str, base: &str) -> bool {
    url.strip_prefix(base.trim_end_matches('/')).is_some_and(|r| r.is_empty() || r.starts_with(['/', '?']))
}

fn moved(status: u16, to: &str) -> Error {
    let to = if to.is_empty() { "another address" } else { to };
    let e = Error::new(ErrorKind::Invalid, format!("the server points to {to}, and keys are not sent on"));
    Error { status, ..e }
}

fn net(e: ureq::Error) -> Error {
    Error::new(ErrorKind::Network, format!("connection problem: {e}"))
}

pub(crate) enum Line {
    Data(String),
    Other,
    Failed(Error),
    End,
}

/// Runs a streaming POST on its own thread so the caller can stop waiting at any moment.
pub(crate) fn stream(url: String, headers: Vec<(String, String)>, body: String) -> mpsc::Receiver<Line> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut req = agent().post(&url).header("content-type", "application/json");
        for (k, v) in &headers {
            req = req.header(k, v);
        }
        let resp = match req.send(body.as_bytes()) {
            Ok(r) => r,
            Err(e) => {
                let _ = tx.send(Line::Failed(net(e)));
                return;
            }
        };
        let status = resp.status().as_u16();
        let retry = resp.headers().get("retry-after").and_then(|v| v.to_str().ok()?.parse().ok());
        if (300..400).contains(&status) {
            let to = resp.headers().get("location").and_then(|v| v.to_str().ok()).unwrap_or("");
            let _ = tx.send(Line::Failed(moved(status, to)));
            return;
        }
        let mut reader = BufReader::new(resp.into_body().into_reader());
        if status >= 400 {
            let mut text = String::new();
            let _ = reader.take(64 * 1024).read_to_string(&mut text);
            let mut e = Error::from_response(status, &text);
            e.retry_after = e.retry_after.or(retry);
            let _ = tx.send(Line::Failed(e));
            return;
        }
        let mut line = vec![];
        loop {
            line.clear();
            let msg = match reader.read_until(b'\n', &mut line) {
                Ok(0) => Line::End,
                // One broken letter must not cost an answer that is already paid for.
                Ok(_) => match String::from_utf8_lossy(&line).trim_end().strip_prefix("data:") {
                    Some(d) => Line::Data(d.trim_start().to_string()),
                    None => Line::Other,
                },
                Err(e) => Line::Failed(Error::new(ErrorKind::Network, format!("connection dropped: {e}"))),
            };
            let stop = matches!(msg, Line::End | Line::Failed(_));
            if tx.send(msg).is_err() || stop {
                return;
            }
        }
    });
    rx
}

pub(crate) enum Body {
    None,
    Json(Value),
    /// Content type and bytes.
    Raw(String, Vec<u8>),
}

enum Step {
    /// Content type and bytes.
    Done(String, Vec<u8>),
    /// Status and new address.
    Moved(u16, String),
}

impl Provider {
    /// One plain request. Returns the content type and the bytes.
    pub(crate) fn call(
        &self,
        method: &str,
        path: &str,
        extra: &[(&str, &str)],
        body: Body,
    ) -> Result<(String, Vec<u8>), Error> {
        let full = path.starts_with("https://") || path.starts_with("http://");
        let mut url = if full { path.to_string() } else { self.url(path) };
        // A file may live somewhere else. Each step decides anew whether the key goes along.
        for _ in 0..6 {
            match self.call_once(method, &url, extra, &body)? {
                Step::Done(ty, bytes) => return Ok((ty, bytes)),
                Step::Moved(_, to) if method == "GET" && !to.is_empty() => url = crate::web::join(&url, &to),
                Step::Moved(status, to) => return Err(moved(status, &to)),
            }
        }
        Err(Error::new(ErrorKind::Invalid, "the server keeps pointing somewhere else"))
    }

    fn call_once(&self, method: &str, url: &str, extra: &[(&str, &str)], body: &Body) -> Result<Step, Error> {
        // The key only ever goes to the provider's own server.
        let headers = if is_under(url, &self.base_url) { self.headers() } else { vec![] };
        let all = headers.iter().map(|(k, v)| (k.as_str(), v.as_str())).chain(extra.iter().copied());
        let limit = Some(Duration::from_secs(660));
        let sent = match method {
            "GET" | "DELETE" => {
                let mut r = if method == "GET" { agent().get(url) } else { agent().delete(url) };
                for (k, v) in all {
                    r = r.header(k, v);
                }
                r.config().timeout_global(limit).build().call()
            }
            _ => {
                let mut r = agent().post(url);
                for (k, v) in all {
                    r = r.header(k, v);
                }
                let r = r.config().timeout_global(limit).build();
                match body {
                    Body::None => r.send_empty(),
                    Body::Json(v) => {
                        r.header("content-type", "application/json").send(v.to_string().as_bytes())
                    }
                    Body::Raw(ty, bytes) => r.header("content-type", ty).send(&bytes[..]),
                }
            }
        };
        let resp = sent.map_err(net)?;
        let status = resp.status().as_u16();
        let head = |n: &str| resp.headers().get(n).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        let (ty, to) = (head("content-type"), head("location"));
        if (300..400).contains(&status) {
            return Ok(Step::Moved(status, to));
        }
        let mut bytes = Vec::new();
        resp.into_body()
            .into_reader()
            .take(512 * 1024 * 1024)
            .read_to_end(&mut bytes)
            .map_err(|e| Error::new(ErrorKind::Network, format!("connection dropped: {e}")))?;
        if status >= 400 {
            return Err(Error::from_response(status, &String::from_utf8_lossy(&bytes)).cleaned(self));
        }
        Ok(Step::Done(ty, bytes))
    }

    pub(crate) fn json(&self, method: &str, path: &str, body: Body) -> Result<Value, Error> {
        let (_, bytes) = self.call(method, path, &[], body)?;
        serde_json::from_slice(&bytes)
            .map_err(|_| Error::new(ErrorKind::Network, "the server sent an unreadable answer"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Secret, Wire};
    use std::io::Write;
    use std::sync::Mutex;

    /// A server that gives everyone the same answer and remembers what it was sent.
    fn site(answer: String) -> (String, Arc<Mutex<Vec<String>>>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (url, seen) = (format!("http://{}", l.local_addr().unwrap()), Arc::new(Mutex::new(vec![])));
        let log = seen.clone();
        std::thread::spawn(move || {
            for mut c in l.incoming().flatten() {
                let (mut head, mut line) = (String::new(), String::new());
                let mut r = BufReader::new(c.try_clone().unwrap());
                while r.read_line(&mut line).is_ok_and(|n| n > 2) {
                    head += &std::mem::take(&mut line);
                }
                log.lock().unwrap().push(head.to_lowercase());
                let _ = c.write_all(answer.as_bytes());
            }
        });
        (url, seen)
    }

    #[test]
    fn a_redirect_does_not_carry_the_key_away() {
        let (other, got) = site("HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}".into());
        let (own, first) = site(format!(
            "HTTP/1.1 302 Found\r\nlocation: {other}/file\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        ));
        for wire in [Wire::Anthropic, Wire::OpenAi] {
            let key = Some(Secret::new("test-key-123456"));
            let p = Provider { id: "x".into(), wire, base_url: own.clone(), key };
            // A file is fetched from its new place, without the key.
            assert_eq!(p.call("GET", "files/1", &[], Body::None).unwrap().1, b"{}");
            // Anything that sends work stops there.
            let e = p.call("POST", "messages", &[], Body::Json(Value::Null)).unwrap_err();
            assert!(e.message.contains(&other) && !e.can_retry(), "{e}");
            let rx = stream(format!("{own}/messages"), p.headers(), "{}".into());
            assert!(matches!(rx.recv().unwrap(), Line::Failed(e) if e.status == 302));
        }
        assert!(first.lock().unwrap().iter().all(|h| h.contains("test-key-123456")));
        let got = got.lock().unwrap();
        assert_eq!(got.len(), 2);
        assert!(got.iter().all(|h| !h.contains("test-key")), "{got:?}");
    }

    #[test]
    fn a_longer_host_name_is_another_server() {
        for good in ["https://a.com/v1", "https://a.com/v1/x", "https://a.com/v1?x"] {
            assert!(is_under(good, "https://a.com/v1/"), "{good}");
        }
        for bad in
            ["https://a.com.b.net/x", "https://a.community/x", "https://a.com@b.net/", "http://a.com/x"]
        {
            assert!(!is_under(bad, "https://a.com"), "{bad}");
        }
    }
}
