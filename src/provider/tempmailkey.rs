//! tempmailkey.com API v1: https://tempmailkey.com/developers
//! One POST makes an inbox and hands out its key, which is all it takes to
//! read it (sent as `Authorization: Bearer`; no account). The address is
//! always random; attachments are dropped by the service, which keeps only
//! their names, so none are listed here. `/inbox/wait` answers as soon as
//! mail arrives, which serves as the push stream.

use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, Utc};
use reqwest::blocking::RequestBuilder;
use serde_json::{Value, json};

use super::mailtm::format_addr;
use super::{
    Capabilities, CreateOpts, Inbox, Message, Provider, PushEvent, PushStream, Summary, base_url,
    domain_unavailable, opt_str, parse_date, str_field,
};
use crate::error::{Error, Result, message_not_found, unsupported};
use crate::http::Http;

const BASE: &str = "https://tempmailkey.com/api/v1";

/// The service holds a wait for 25 s; its docs ask for a timeout of 30 s
/// or more.
const WAIT_TIMEOUT: StdDuration = StdDuration::from_secs(40);

pub struct TempmailKey {
    base: String,
    http: Http,
}

impl TempmailKey {
    pub fn new() -> Self {
        TempmailKey {
            base: base_url("tempmailkey", BASE),
            http: Http::new("tempmailkey"),
        }
    }

    #[cfg(test)]
    pub fn at(base: String) -> Self {
        TempmailKey {
            base,
            http: Http::new("tempmailkey"),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// A call with the inbox's key. An expired inbox is a 410.
    fn authed(&self, inbox: &Inbox, build: impl Fn() -> RequestBuilder) -> Result<Value> {
        let key = inbox.cred_str("key").unwrap_or_default();
        match self.http.json(|| build().bearer_auth(key)) {
            Err(Error::BadResponse {
                status: Some(410), ..
            }) => Err(Error::Expired(inbox.address.clone())),
            other => other,
        }
    }
}

fn summary(m: &Value) -> Summary {
    Summary {
        id: str_field(m, "id").to_string(),
        from: format_addr(&m["from"]),
        subject: str_field(m, "subject").to_string(),
        intro: String::new(),
        date: parse_date(&m["received_at"]),
        // The service's `read` is set by any fetch, a preview or a `wait`
        // looking for a match included: tmpmail's own list decides.
        seen: false,
        has_attachments: false,
    }
}

/// The service switches remote images off by renaming their `src`; its own
/// pages rename it back on request. Here they get it back at once, and load
/// only with `--images` (or the app's setting), like any provider's.
fn restore_images(html: &str) -> String {
    html.replace(" data-tmk-src=", " src=")
}

impl Provider for TempmailKey {
    fn id(&self) -> &'static str {
        "tempmailkey"
    }
    fn name(&self) -> &'static str {
        "tempmailkey"
    }
    fn website(&self) -> &'static str {
        "https://tempmailkey.com"
    }

    fn caps(&self) -> Capabilities {
        Capabilities {
            private: true,
            custom_user: false,
            choose_domain: true,
            attachments: false,
            raw: false,
            delete_message: false,
            delete_inbox: true,
            login: false,
            lifetime: "24 hours",
        }
    }

    fn domains(&self) -> Result<Vec<String>> {
        let v: Value = self
            .http
            .json(|| self.http.client().get(self.url("/domains")))?;
        let domains: Vec<String> = v["domains"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        if domains.is_empty() {
            return Err(self.http.bad("no active domains"));
        }
        Ok(domains)
    }

    fn create(&self, opts: &CreateOpts) -> Result<Inbox> {
        if opts.user.is_some() {
            return Err(unsupported(self.id(), "choosing the username"));
        }
        let mut body = json!({});
        if let Some(d) = &opts.domain {
            let domains = self.domains()?;
            if !domains.contains(d) {
                return Err(domain_unavailable(self.id(), d, &domains));
            }
            body["domain"] = json!(d);
        }
        let v: Value = self
            .http
            .json(|| self.http.client().post(self.url("/inbox")).json(&body))?;
        let (address, key) = (str_field(&v, "address"), str_field(&v, "key"));
        if address.is_empty() || key.is_empty() {
            return Err(self.http.bad("address or key missing"));
        }
        let mut inbox = Inbox::new(self.id(), address.to_string(), json!({ "key": key }));
        inbox.expires_at =
            Some(parse_date(&v["expires_at"]).unwrap_or_else(|| Utc::now() + Duration::hours(24)));
        Ok(inbox)
    }

    fn list(&self, inbox: &mut Inbox) -> Result<Vec<Summary>> {
        let v = self.authed(inbox, || self.http.client().get(self.url("/inbox")))?;
        let Some(messages) = v["messages"].as_array() else {
            return Err(self.http.bad("no message list"));
        };
        // It can be extended on the website, which takes the same key.
        if let Some(t) = parse_date(&v["expires_at"]) {
            inbox.expires_at = Some(t);
        }
        Ok(messages.iter().map(summary).collect())
    }

    fn get(&self, inbox: &mut Inbox, id: &str) -> Result<Message> {
        let v = match self.authed(inbox, || {
            self.http.client().get(self.url(&format!("/messages/{id}")))
        }) {
            Err(Error::NotFound(_)) => return Err(message_not_found(id)),
            other => other?,
        };
        Ok(Message {
            id: str_field(&v, "id").to_string(),
            from: format_addr(&v["from"]),
            to: vec![inbox.address.clone()],
            subject: str_field(&v, "subject").to_string(),
            date: parse_date(&v["received_at"]),
            text: opt_str(&v, "text"),
            html: opt_str(&v, "html").map(|h| restore_images(&h)),
            attachments: Vec::new(),
        })
    }

    fn delete_inbox(&self, inbox: &mut Inbox) -> Result<()> {
        self.authed(inbox, || self.http.client().delete(self.url("/inbox")))
            .map(|_| ())
    }

    /// The website extends an inbox up to 7 days in total.
    fn latest_expiry(&self, inbox: &Inbox) -> Option<DateTime<Utc>> {
        Some(inbox.created_at + Duration::days(7))
    }

    fn push(&self, inbox: &Inbox) -> Option<Box<dyn PushStream>> {
        Some(Box::new(Wait {
            url: self.url("/inbox/wait"),
            key: inbox.cred_str("key")?.to_string(),
            http: self.http.no_retries(),
        }))
    }
}

/// Repeated `/inbox/wait` calls. The first has no `after`, so mail that came
/// before the stream was up is announced too (listing it again is harmless).
/// The stream counts as connected once the service has answered one wait:
/// it refuses them past five open ones per inbox (429), and until then (or
/// after a refusal) the inbox is polled as usual.
struct Wait {
    url: String,
    key: String,
    http: Http,
}

impl PushStream for Wait {
    fn run(self: Box<Self>, event: &mut dyn FnMut(PushEvent) -> bool) -> Result<()> {
        let mut connected = false;
        let mut after: Option<String> = None;
        loop {
            let started = std::time::Instant::now();
            // 204 without a body: nothing new in 25 s.
            let body = self.http.bytes(|| {
                let req = self.http.client().get(&self.url).timeout(WAIT_TIMEOUT);
                let req = req.bearer_auth(&self.key);
                match &after {
                    Some(id) => req.query(&[("after", id)]),
                    None => req,
                }
            })?;
            if !connected {
                connected = true;
                if !event(PushEvent::Connected) {
                    return Ok(());
                }
            }
            let v: Value = serde_json::from_slice(&body).unwrap_or_default();
            // Ids are ULIDs: the greatest is the newest.
            let newest = v["messages"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|m| str_field(m, "id"))
                .max()
                .filter(|id| Some(*id) > after.as_deref());
            if let Some(id) = newest {
                after = Some(id.to_string());
                if !event(PushEvent::Mail) {
                    return Ok(());
                }
            } else if started.elapsed() < StdDuration::from_secs(5) {
                // An immediate empty answer would make this loop spin; let
                // the caller reconnect later instead.
                return Ok(());
            } else if !event(PushEvent::Alive) {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mockito::{Matcher, Server};

    fn provider(s: &Server) -> TempmailKey {
        TempmailKey::at(s.url())
    }

    fn inbox() -> Inbox {
        Inbox::new("tempmailkey", "a1@k.example".into(), json!({"key": "k1"}))
    }

    #[test]
    fn create_list_and_read() {
        let mut s = Server::new();
        s.mock("GET", "/domains")
            .with_body(r#"{"domains":["j.example","k.example"]}"#)
            .create();
        s.mock("POST", "/inbox")
            .match_body(Matcher::Json(json!({"domain": "k.example"})))
            .with_status(201)
            .with_body(
                r#"{"address":"a1@k.example","domain":"k.example","key":"k1",
                "created_at":"2026-12-14T23:20:00Z","expires_at":"2026-12-15T23:20:00Z"}"#,
            )
            .create();
        s.mock("GET", "/inbox")
            .match_header("authorization", "Bearer k1")
            .with_body(
                r#"{"address":"a1@k.example","expires_at":"2026-12-16T23:20:00Z","messages":[
                {"id":"01M9","from":{"address":"x@y.z","name":"Shop"},"subject":"Your code",
                "received_at":"2026-12-14T23:22:40Z","attachments":[],"read":true}]}"#,
            )
            .create();
        s.mock("GET", "/messages/01M9")
            .match_header("authorization", "Bearer k1")
            .with_body(
                r#"{"id":"01M9","from":{"address":"x@y.z","name":"Shop"},"subject":"Your code",
                "received_at":"2026-12-14T23:22:40Z","text":"code 482913\n",
                "html":"<img alt=\"p\" data-tmk-src=\"https://e.example/a.png\">"}"#,
            )
            .create();
        let p = provider(&s);
        let mut inbox = p
            .create(&CreateOpts {
                domain: Some("k.example".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(inbox.address, "a1@k.example");
        assert_eq!(inbox.expires_at, parse_date(&json!("2026-12-15T23:20:00Z")));
        let list = p.list(&mut inbox).unwrap();
        assert_eq!(list[0].from, "Shop <x@y.z>");
        assert!(!list[0].seen);
        assert_eq!(inbox.expires_at, parse_date(&json!("2026-12-16T23:20:00Z")));
        let msg = p.get(&mut inbox, "01M9").unwrap();
        assert_eq!(msg.text.as_deref(), Some("code 482913\n"));
        assert_eq!(
            msg.html.as_deref(),
            Some(r#"<img alt="p" src="https://e.example/a.png">"#)
        );
    }

    #[test]
    fn unsuitable_options_make_no_inbox() {
        let mut s = Server::new();
        s.mock("GET", "/domains")
            .with_body(r#"{"domains":["k.example"]}"#)
            .create();
        let create = s.mock("POST", "/inbox").expect(0).create();
        let p = provider(&s);
        let user = CreateOpts {
            user: Some("me".into()),
            ..Default::default()
        };
        assert!(matches!(p.create(&user), Err(Error::Unsupported { .. })));
        let domain = CreateOpts {
            domain: Some("other.example".into()),
            ..Default::default()
        };
        assert!(matches!(
            p.create(&domain),
            Err(Error::DomainUnavailable { .. })
        ));
        create.assert();
    }

    #[test]
    fn expired_inbox_and_missing_message_are_reported() {
        let mut s = Server::new();
        s.mock("GET", "/inbox")
            .with_status(410)
            .with_body(r#"{"error":{"code":"inbox_expired","message":"The inbox has expired."}}"#)
            .create();
        s.mock("GET", "/messages/01M9")
            .with_status(404)
            .with_body(r#"{"error":{"code":"message_not_found","message":"No such message."}}"#)
            .create();
        let p = provider(&s);
        assert!(matches!(p.list(&mut inbox()), Err(Error::Expired(_))));
        let err = p.get(&mut inbox(), "01M9").unwrap_err();
        assert_eq!(err.to_string(), "message 01M9 not found");
    }

    #[test]
    fn waiting_announces_mail_and_asks_for_newer() {
        let mut s = Server::new();
        let first = s
            .mock("GET", "/inbox/wait")
            .match_query(Matcher::Missing)
            .match_header("authorization", "Bearer k1")
            .with_body(r#"{"messages":[{"id":"01M9"},{"id":"01M8"}]}"#)
            .create();
        let next = s
            .mock("GET", "/inbox/wait")
            .match_query(Matcher::UrlEncoded("after".into(), "01M9".into()))
            .with_status(204)
            .create();
        let mut events = Vec::new();
        // The empty answer comes at once, so the stream ends.
        provider(&s)
            .push(&inbox())
            .unwrap()
            .run(&mut |e| {
                events.push(e);
                true
            })
            .unwrap();
        assert_eq!(events, [PushEvent::Connected, PushEvent::Mail]);
        first.assert();
        next.assert();
    }

    #[test]
    fn a_refused_wait_closes_the_stream_without_connecting() {
        let mut s = Server::new();
        let refused = s
            .mock("GET", "/inbox/wait")
            .with_status(429)
            .with_header("retry-after", "20")
            .expect(1)
            .create();
        let mut events = Vec::new();
        let err = provider(&s)
            .push(&inbox())
            .unwrap()
            .run(&mut |e| {
                events.push(e);
                true
            })
            .unwrap_err();
        assert!(matches!(err, Error::RateLimited { .. }), "{err}");
        assert!(events.is_empty());
        refused.assert();
    }
}
