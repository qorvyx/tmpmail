//! tempmail.lol v2 API: https://github.com/tempmail-lol/server/wiki/v2-API-Endpoints
//! One POST to create, one GET to poll. Free inboxes live one hour and their
//! messages carry no id, so ids are derived from their content.
//!
//! Creating an inbox needs the user's own API key (a free account at
//! tempmail.lol/account), sent as `Authorization: Bearer`; reading one by
//! its token works without, so the key goes only with the create call (an
//! expired key can't stop an inbox from being read). The key comes from
//! the config ([`set_key`]), is read at each call (a key saved in the
//! desktop app applies at once), and is sent only to tempmail.lol (reqwest
//! drops the header on a redirect to another host).

use std::sync::{Mutex, PoisonError};

use chrono::{Duration, Utc};
use reqwest::blocking::RequestBuilder;
use serde_json::{Value, json};

use super::{
    Capabilities, CreateOpts, Inbox, Message, Provider, Summary, base_url, opt_str, parse_date,
    str_field, synthetic_id,
};
use crate::config::{ApiKey, TEMPMAIL_LOL_KEY_ENV};
use crate::error::{Error, Result, message_not_found, unsupported};
use crate::http::Http;

const BASE: &str = "https://api.tempmail.lol/v2";

/// Where a free key is made.
pub const ACCOUNT_URL: &str = "https://tempmail.lol/account";

/// The key from the config or the environment (see [`set_key`]).
static KEY: Mutex<Option<ApiKey>> = Mutex::new(None);

/// Sets the API key used from now on (`None`: no key). The config sets it
/// when it is loaded, the desktop app's settings again when saved.
pub(crate) fn set_key(key: Option<&ApiKey>) {
    *KEY.lock().unwrap_or_else(PoisonError::into_inner) = key.cloned();
}

fn configured_key() -> Option<ApiKey> {
    KEY.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// What to do without a key, or with one the API refuses.
fn key_hint() -> String {
    format!(
        "get a free API key at {ACCOUNT_URL}, then set it in {TEMPMAIL_LOL_KEY_ENV} or as \
         tempmail_lol_key in the config file"
    )
}

/// Why tempmail.lol can't make inboxes without a key, for `providers`, the
/// fallback and the front ends.
pub const NEEDS_KEY: &str = "needs your own free API key";

pub struct TempmailLol {
    base: String,
    http: Http,
    /// A key to use instead of the configured one (tests).
    key_override: Option<Option<ApiKey>>,
}

impl TempmailLol {
    pub fn new() -> Self {
        TempmailLol {
            base: base_url("tempmail_lol", BASE),
            http: Http::new("tempmail_lol"),
            key_override: None,
        }
    }

    /// The configured key, read at each call.
    fn key(&self) -> Option<ApiKey> {
        match &self.key_override {
            Some(key) => key.clone(),
            None => configured_key(),
        }
    }

    /// `req` with `key`, and whether it went: only to tempmail.lol (or a
    /// local test server); `TMPMAIL_TEMPMAIL_LOL_URL` pointing elsewhere
    /// gets no key.
    fn authed(&self, req: RequestBuilder, key: &ApiKey) -> (RequestBuilder, bool) {
        if key_may_go_to(&self.base) {
            (req.bearer_auth(key.expose()), true)
        } else {
            (req, false)
        }
    }

    /// Every email the inbox has received. The API hands out each email
    /// once, so the ones fetched are kept with the inbox (it lives an hour)
    /// and merged with whatever the API returns now.
    fn emails(&self, inbox: &mut Inbox) -> Result<Vec<Message>> {
        let token = inbox.cred_str("token").unwrap_or_default().to_string();
        let v: Value = match self.http.json(|| {
            self.http
                .client()
                .get(format!("{}/inbox", self.base))
                .query(&[("token", &token)])
        }) {
            Err(Error::NotFound(_)) => return Err(Error::Expired(inbox.address.clone())),
            other => other?,
        };
        if v["expired"].as_bool() == Some(true) {
            return Err(Error::Expired(inbox.address.clone()));
        }
        let mut kept = kept(inbox);
        let before = kept.len();
        for e in v["emails"].as_array().into_iter().flatten() {
            if !kept.contains(e) {
                kept.push(e.clone());
            }
        }
        if kept.len() != before {
            inbox.set_cred("emails", kept.clone());
        }
        Ok(kept.iter().map(|e| to_message(e, &inbox.address)).collect())
    }
}

/// Whether the key may be sent to `base`: tempmail.lol's API over HTTPS,
/// or a server on this machine (tests).
fn key_may_go_to(base: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base) else {
        return false;
    };
    match url.host_str() {
        Some("api.tempmail.lol") => url.scheme() == "https",
        Some("127.0.0.1" | "localhost" | "[::1]") => true,
        _ => false,
    }
}

/// The raw emails stored with the inbox by earlier fetches.
fn kept(inbox: &Inbox) -> Vec<Value> {
    inbox
        .credential
        .get("emails")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn to_message(e: &Value, address: &str) -> Message {
    let date = parse_date(&e["date"]);
    let from = str_field(e, "from");
    let subject = str_field(e, "subject");
    let id = match e.get("_id").or_else(|| e.get("id")).and_then(Value::as_str) {
        Some(id) => id.to_string(),
        None => synthetic_id(&[&e["date"].to_string(), from, subject]),
    };
    Message {
        id,
        from: from.to_string(),
        to: vec![match str_field(e, "to") {
            "" => address.to_string(),
            to => to.to_string(),
        }],
        subject: subject.to_string(),
        date,
        text: opt_str(e, "body"),
        html: opt_str(e, "html"),
        attachments: Vec::new(),
    }
}

impl Provider for TempmailLol {
    fn id(&self) -> &'static str {
        "tempmail_lol"
    }
    fn name(&self) -> &'static str {
        "tempmail.lol"
    }
    fn website(&self) -> &'static str {
        "https://tempmail.lol"
    }

    fn caps(&self) -> Capabilities {
        Capabilities {
            private: true,
            custom_user: false,
            choose_domain: false,
            attachments: false,
            raw: false,
            delete_message: false,
            delete_inbox: false,
            login: false,
            lifetime: "1 hour",
        }
    }

    fn domains(&self) -> Result<Vec<String>> {
        Err(unsupported(self.id(), "listing domains (they rotate)"))
    }

    fn setup_missing(&self) -> Option<String> {
        self.key().is_none().then(|| {
            format!("{NEEDS_KEY}: set {TEMPMAIL_LOL_KEY_ENV} or tempmail_lol_key ({ACCOUNT_URL})")
        })
    }

    fn health(&self) -> Result<()> {
        // An unknown token gets a JSON 404 `{"expired":true}`: the API is up.
        match self.http.json::<Value>(|| {
            self.http
                .client()
                .get(format!("{}/inbox", self.base))
                .query(&[("token", "tmpmail-health-check")])
        }) {
            Ok(_) | Err(Error::NotFound(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn create(&self, opts: &CreateOpts) -> Result<Inbox> {
        if opts.user.is_some() {
            return Err(unsupported(self.id(), "choosing the username"));
        }
        if opts.domain.is_some() {
            return Err(unsupported(self.id(), "choosing the domain"));
        }
        let Some(key) = self.key() else {
            return Err(Error::Usage(format!(
                "tempmail_lol {NEEDS_KEY} to make inboxes: {}",
                key_hint()
            )));
        };
        let sent = key_may_go_to(&self.base);
        let v: Value = match self.http.json(|| {
            let req = self
                .http
                .client()
                .post(format!("{}/inbox/create", self.base))
                .json(&json!({}));
            self.authed(req, &key).0
        }) {
            // The API's own words aren't quoted: the key is the user's to
            // check, and the answer is the same for a bad or expired one.
            Err(Error::Auth { provider, .. }) if sent => {
                return Err(Error::Auth {
                    provider,
                    detail: format!("the API key was refused; {}", key_hint()),
                });
            }
            other => other?,
        };
        let (address, token) = (str_field(&v, "address"), str_field(&v, "token"));
        if address.is_empty() || token.is_empty() {
            return Err(self.http.bad("address or token missing"));
        }
        let mut inbox = Inbox::new(self.id(), address.to_string(), json!({ "token": token }));
        inbox.expires_at = Some(Utc::now() + Duration::hours(1));
        Ok(inbox)
    }

    fn list(&self, inbox: &mut Inbox) -> Result<Vec<Summary>> {
        Ok(self.emails(inbox)?.iter().map(Message::summary).collect())
    }

    fn get(&self, inbox: &mut Inbox, id: &str) -> Result<Message> {
        // Messages never change, so a stored one is current.
        let address = inbox.address.clone();
        if let Some(m) = kept(inbox)
            .iter()
            .map(|e| to_message(e, &address))
            .find(|m| m.id == id)
        {
            return Ok(m);
        }
        self.emails(inbox)?
            .into_iter()
            .find(|m| m.id == id)
            .ok_or_else(|| message_not_found(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mockito::{Matcher, Server};

    const KEY: &str = "tempmail.20260101.testkey";

    fn key() -> Option<ApiKey> {
        ApiKey::new(KEY).unwrap()
    }

    #[test]
    fn create_and_list_with_synthetic_ids() {
        let mut s = Server::new();
        s.mock("POST", "/inbox/create")
            .match_header("authorization", format!("Bearer {KEY}").as_str())
            .with_body(r#"{"address":"a1@kf.imagesthere.com","token":"t1"}"#)
            .create();
        s.mock("GET", "/inbox")
            .match_query(Matcher::UrlEncoded("token".into(), "t1".into()))
            .match_header("authorization", Matcher::Missing)
            .with_body(
                r#"{"emails":[{"from":"x@y.z","to":"a1@kf.imagesthere.com","subject":"S",
                "body":"code 9999","html":null,"date":1791194910000}],"expired":false}"#,
            )
            .create();
        let p = TempmailLol {
            base: s.url(),
            http: Http::new("tempmail_lol"),
            key_override: Some(key()),
        };
        let mut inbox = p.create(&CreateOpts::default()).unwrap();
        let list = p.list(&mut inbox).unwrap();
        assert_eq!(list.len(), 1);
        let msg = p.get(&mut inbox, &list[0].id).unwrap();
        assert_eq!(msg.text.as_deref(), Some("code 9999"));
        assert!(msg.html.is_none());
    }

    #[test]
    fn keeps_emails_the_api_returns_only_once() {
        let mut s = Server::new();
        let first = s
            .mock("GET", "/inbox")
            .match_query(Matcher::Any)
            .with_body(
                r#"{"emails":[{"from":"x@y.z","subject":"S","body":"code 9999",
                "date":1791194910000}],"expired":false}"#,
            )
            .expect(1)
            .create();
        let p = TempmailLol {
            base: s.url(),
            http: Http::new("tempmail_lol"),
            key_override: Some(key()),
        };
        let mut inbox = Inbox::new("tempmail_lol", "a@b.c".into(), json!({"token":"t"}));
        let id = p.list(&mut inbox).unwrap()[0].id.clone();
        first.assert();
        s.mock("GET", "/inbox")
            .match_query(Matcher::Any)
            .with_body(r#"{"emails":[],"expired":false}"#)
            .create();
        assert_eq!(p.list(&mut inbox).unwrap().len(), 1);
        assert_eq!(
            p.get(&mut inbox, &id).unwrap().text.as_deref(),
            Some("code 9999")
        );
    }

    #[test]
    fn encoded_headers_are_decoded() {
        let mut s = Server::new();
        s.mock("GET", "/inbox")
            .match_query(Matcher::Any)
            .with_body(
                r#"{"emails":[{"from":"=?utf-8?q?Zo=C3=AB_=C3=9Cnicode?= <hello@example.org>",
                "subject":"=?utf-8?b?Q2Fmw6kgcsOpc3Vtw6kg4pyT?= code",
                "body":"Grüße, code 551177\r\n","date":1791194910000}],"expired":false}"#,
            )
            .create();
        let p = super::super::Decoded(Box::new(TempmailLol {
            base: s.url(),
            http: Http::new("tempmail_lol"),
            key_override: Some(key()),
        }));
        let mut inbox = Inbox::new("tempmail_lol", "a@b.c".into(), json!({"token":"t"}));
        let list = p.list(&mut inbox).unwrap();
        assert_eq!(list[0].from, "Zoë Ünicode <hello@example.org>");
        assert_eq!(list[0].subject, "Café résumé ✓ code");
        assert_eq!(list[0].intro, "Grüße, code 551177");
        let msg = p.get(&mut inbox, &list[0].id).unwrap();
        assert_eq!(msg.subject, "Café résumé ✓ code");
    }

    #[test]
    fn expired_inbox_is_reported() {
        let mut s = Server::new();
        s.mock("GET", "/inbox")
            .match_query(Matcher::Any)
            .with_body(r#"{"emails":[],"expired":true}"#)
            .create();
        let p = TempmailLol {
            base: s.url(),
            http: Http::new("tempmail_lol"),
            key_override: Some(key()),
        };
        let mut inbox = Inbox::new("tempmail_lol", "a@b.c".into(), json!({"token":"t"}));
        assert!(matches!(p.list(&mut inbox), Err(Error::Expired(_))));
    }

    #[test]
    fn expired_inbox_404_is_reported_as_expired() {
        let mut s = Server::new();
        s.mock("GET", "/inbox")
            .match_query(Matcher::Any)
            .with_status(404)
            .with_body(r#"{"expired":true}"#)
            .create();
        let p = TempmailLol {
            base: s.url(),
            http: Http::new("tempmail_lol"),
            key_override: Some(key()),
        };
        let mut inbox = Inbox::new("tempmail_lol", "a@b.c".into(), json!({"token":"t"}));
        assert!(matches!(p.list(&mut inbox), Err(Error::Expired(_))));
    }

    #[test]
    fn without_a_key_create_is_a_usage_error_and_sends_nothing() {
        let mut s = Server::new();
        let create = s.mock("POST", "/inbox/create").expect(0).create();
        let p = TempmailLol {
            base: s.url(),
            http: Http::new("tempmail_lol"),
            key_override: Some(None),
        };
        let err = p.create(&CreateOpts::default()).unwrap_err();
        assert!(matches!(err, Error::Usage(_)), "{err:?}");
        let text = err.to_string();
        assert!(text.contains(TEMPMAIL_LOL_KEY_ENV), "{text}");
        assert!(text.contains("tempmail_lol_key"), "{text}");
        assert!(text.contains(ACCOUNT_URL), "{text}");
        assert!(p.setup_missing().unwrap().contains(NEEDS_KEY));
        create.assert();
    }

    #[test]
    fn a_refused_key_gets_a_hint_and_is_never_quoted() {
        let mut s = Server::new();
        s.mock("POST", "/inbox/create")
            .with_status(403)
            .with_body(format!(
                r#"{{"error":"An account is required. Bearer {KEY}","captcha_required":true}}"#
            ))
            .create();
        let p = TempmailLol {
            base: s.url(),
            http: Http::new("tempmail_lol"),
            key_override: Some(key()),
        };
        assert!(p.setup_missing().is_none());
        let err = p.create(&CreateOpts::default()).unwrap_err();
        assert!(matches!(err, Error::Auth { .. }), "{err:?}");
        assert!(err.is_provider_failure());
        let text = err.to_string();
        assert!(text.contains("API key was refused"), "{text}");
        assert!(text.contains(ACCOUNT_URL), "{text}");
        assert!(!text.contains("testkey"), "{text}");
        assert!(!format!("{err:?}").contains("testkey"));
    }

    #[test]
    fn the_key_goes_only_to_tempmail_lol() {
        assert!(key_may_go_to("https://api.tempmail.lol/v2"));
        assert!(key_may_go_to("http://127.0.0.1:1234"));
        assert!(!key_may_go_to("http://api.tempmail.lol/v2"));
        assert!(!key_may_go_to("https://api.tempmail.lol.evil.example/v2"));
        assert!(!key_may_go_to("https://evil.example/v2"));
        assert!(!key_may_go_to("not a url"));
        // No Authorization header at all when the base isn't allowed.
        let p = TempmailLol {
            base: "https://evil.example/v2".into(),
            http: Http::new("tempmail_lol"),
            key_override: Some(key()),
        };
        let (req, sent) = p.authed(p.http.client().get("http://127.0.0.1/x"), &key().unwrap());
        assert!(!sent);
        assert!(
            req.build()
                .unwrap()
                .headers()
                .get("authorization")
                .is_none()
        );
        let p = TempmailLol {
            base: "http://127.0.0.1:1".into(),
            ..p
        };
        let (req, sent) = p.authed(p.http.client().get("http://127.0.0.1/x"), &key().unwrap());
        assert!(sent);
        let req = req.build().unwrap();
        let auth = req.headers().get("authorization").unwrap();
        assert!(auth.is_sensitive());
    }
}
