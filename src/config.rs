//! Optional config file plus environment overrides, for interactive use and CI.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::error::{Error, Result};
use crate::provider;

/// Seconds between inbox checks when nothing sets them.
pub const DEFAULT_POLL_INTERVAL: u64 = 5;
/// Seconds before a request gives up when nothing sets it.
pub const DEFAULT_HTTP_TIMEOUT: u64 = 20;
/// The longest request timeout accepted (a day): far more would overflow
/// the clock arithmetic of a request's deadline.
const MAX_HTTP_TIMEOUT: u64 = 86_400;

/// tmpmail's settings: the config file plus environment overrides.
///
/// Known keys are checked strictly (type and value); unknown ones are kept
/// aside and reported as warnings, so a newer key (or a typo) never stops an
/// older tmpmail from starting.
///
/// Fields can be added in any release, so the struct is `#[non_exhaustive]`:
/// read one with [`Config::load`] (or [`Config::parse`]), or build one with
/// `Config::default()` and then set fields. Fields set by hand skip the
/// checks `load` makes (provider ids, `http_timeout` from 1 to 86400).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct Config {
    /// Provider ids tried in order by `new`.
    pub providers: Option<Vec<String>>,
    pub browser: Option<String>,
    pub clipboard_cmd: Option<String>,
    /// Pager for long messages (default: $PAGER, else less).
    pub pager: Option<String>,
    /// Seconds between inbox checks in `wait` and `watch`.
    pub poll_interval: Option<u64>,
    /// Default `wait` timeout in seconds.
    pub timeout: Option<u64>,
    /// Use providers' push streams in `wait` and `watch` (default true).
    pub push: Option<bool>,
    /// Seconds before a single request to a provider gives up (default 20;
    /// `TMPMAIL_HTTP_TIMEOUT` wins over it).
    pub http_timeout: Option<u64>,
    /// The user's own tempmail.lol API key (`TMPMAIL_TEMPMAIL_LOL_KEY` wins
    /// over it). A secret: its `Debug` prints no key.
    #[serde(deserialize_with = "optional_key")]
    pub tempmail_lol_key: Option<ApiKey>,
    /// Top-level keys this version doesn't know (names only), ignored.
    #[serde(flatten)]
    unknown: BTreeMap<String, IgnoredAny>,
    /// The file this was read from, for the warnings.
    #[serde(skip)]
    source: Option<PathBuf>,
    /// Set when the file holds a key and other users can read it.
    #[serde(skip)]
    exposed_key: bool,
    /// Which key was ignored, and why (it can't be one).
    #[serde(skip)]
    bad_key: Option<String>,
}

/// The environment variable that holds a tempmail.lol API key.
pub const TEMPMAIL_LOL_KEY_ENV: &str = "TMPMAIL_TEMPMAIL_LOL_KEY";

/// A provider's API key: printed by neither `Debug` nor `Display`, so it
/// can't end up in a log, an error or a crash report by accident. The
/// value is reached only through [`ApiKey::expose`].
#[derive(Clone, PartialEq, Eq)]
pub struct ApiKey(String);

impl ApiKey {
    /// A key as given, trimmed; `None` when it is empty. Refused when it
    /// has characters an HTTP header can't carry (the error doesn't quote
    /// it).
    pub fn new(key: &str) -> std::result::Result<Option<Self>, String> {
        let key = key.trim();
        if key.is_empty() {
            return Ok(None);
        }
        if !key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("an API key can only have visible ASCII characters, no spaces".to_string());
        }
        Ok(Some(ApiKey(key.to_string())))
    }

    /// The key itself, to send to its provider and nowhere else.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

/// `msg` (a TOML error, which quotes the line it is about) with every line
/// that mentions `tempmail` or `tmpmail` (any case) hidden whole: such a
/// line may hold a tempmail.lol key (they start with `tempmail.`), under
/// its name or a misspelt one. A quoted config line keeps its `N |` gutter.
pub fn hide_key_lines(msg: &str) -> String {
    msg.lines()
        .map(|line| {
            let lower = line.to_ascii_lowercase();
            if !lower.contains("tempmail") && !lower.contains("tmpmail") {
                return line.to_string();
            }
            let gutter = line
                .find(" | ")
                .filter(|&g| line[..g].trim().chars().all(|c| c.is_ascii_digit()))
                .map_or("", |g| &line[..g + 3]);
            format!("{gutter}(line hidden: it may hold your tempmail.lol key)")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A key in the config file, trimmed: an empty string is no key. It is
/// checked in [`Config::load`], not here: a TOML error quotes its line.
fn optional_key<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<ApiKey>, D::Error> {
    let s = String::deserialize(d)?;
    let s = s.trim();
    Ok((!s.is_empty()).then(|| ApiKey(s.to_string())))
}

impl std::fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ApiKey(redacted)")
    }
}

impl Config {
    pub fn path() -> Option<PathBuf> {
        if let Some(p) = std::env::var_os("TMPMAIL_CONFIG") {
            return Some(PathBuf::from(p));
        }
        dirs::config_dir().map(|d| d.join("tmpmail").join("config.toml"))
    }

    pub fn load() -> Result<Self> {
        let mut cfg = match Self::path() {
            Some(path) => match std::fs::read_to_string(&path) {
                Ok(s) => {
                    // The error quotes the line: never the key's.
                    let mut cfg = Self::parse(&s).map_err(|e| {
                        anyhow::anyhow!("{}", hide_key_lines(&e.to_string()))
                            .context(format!("invalid config {}", path.display()))
                    })?;
                    cfg.exposed_key = cfg.tempmail_lol_key.is_some() && readable_by_others(&path);
                    cfg.source = Some(path);
                    cfg
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
                Err(e) => {
                    return Err(anyhow::Error::from(e)
                        .context(format!("cannot read {}", path.display()))
                        .into());
                }
            },
            None => Config::default(),
        };
        if let Ok(p) = std::env::var("TMPMAIL_PROVIDER") {
            cfg.providers = Some(p.split(',').map(|s| s.trim().to_string()).collect());
        }
        if let Some(t) = env_u64("TMPMAIL_TIMEOUT")? {
            cfg.timeout = Some(t);
        }
        if let Some(t) = env_u64("TMPMAIL_POLL_INTERVAL")? {
            cfg.poll_interval = Some(t);
        }
        if let Ok(v) = std::env::var("TMPMAIL_PUSH") {
            cfg.push = Some(match v.to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => true,
                "0" | "false" | "no" | "off" => false,
                _ => {
                    return Err(Error::Usage(format!(
                        "TMPMAIL_PUSH must be 1 or 0, got {v:?}"
                    )));
                }
            });
        }
        if let Some(ids) = &cfg.providers {
            check_providers(ids)?;
        }
        if let Some(t) = cfg.http_timeout {
            check_http_timeout(t, "http_timeout in the config")?;
        }
        // Checked like the config's key, and wins over it.
        if let Some(t) = env_u64("TMPMAIL_HTTP_TIMEOUT")? {
            check_http_timeout(t, "TMPMAIL_HTTP_TIMEOUT")?;
            cfg.http_timeout = Some(t);
        }
        // The environment's key wins; the file's is checked only if used.
        // One that can't be a key is ignored with a warning: only
        // tempmail.lol needs it, the rest still works.
        let env_key = match std::env::var(TEMPMAIL_LOL_KEY_ENV).map(|v| ApiKey::new(&v)) {
            Ok(Ok(key)) => key,
            Ok(Err(e)) => {
                cfg.bad_key = Some(format!("{TEMPMAIL_LOL_KEY_ENV} is ignored: {e}"));
                None
            }
            Err(_) => None,
        };
        if let Some(key) = env_key {
            cfg.tempmail_lol_key = Some(key);
        } else if let Some(key) = &cfg.tempmail_lol_key
            && let Err(e) = ApiKey::new(key.expose())
        {
            cfg.tempmail_lol_key = None;
            let file = cfg
                .source
                .as_ref()
                .map_or("the config".into(), |p| p.display().to_string());
            cfg.bad_key
                .get_or_insert(format!("tempmail_lol_key in {file} is ignored: {e}"));
        }

        Ok(cfg)
    }

    /// One warning per top-level key this version doesn't know (and
    /// ignores), in order, for the front ends to show.
    pub fn warnings(&self) -> Vec<String> {
        self.warnings_for(self.unknown.keys(), self.exposed_key)
    }

    /// The warnings for unknown keys that `old` didn't have, so a reload
    /// (the desktop app's settings) doesn't repeat what was already shown.
    pub(crate) fn new_warnings(&self, old: &Config) -> Vec<String> {
        let mut out = self.warnings_for(
            self.unknown
                .keys()
                .filter(|k| !old.unknown.contains_key(*k)),
            self.exposed_key && !old.exposed_key,
        );
        if let Some(bad) = &self.bad_key
            && old.bad_key.as_ref() == Some(bad)
        {
            out.retain(|w| *w != format!("tmpmail: {bad}"));
        }
        out
    }

    fn warnings_for<'a>(
        &self,
        keys: impl Iterator<Item = &'a String>,
        exposed_key: bool,
    ) -> Vec<String> {
        let file = self
            .source
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "the config".into());
        let mut out: Vec<String> = keys
            .map(|k| format!("tmpmail: unknown key {k:?} in {file}, ignored"))
            .collect();
        if let Some(bad) = &self.bad_key {
            out.push(format!("tmpmail: {bad}"));
        }
        if exposed_key {
            out.push(format!(
                "tmpmail: {file} holds tempmail_lol_key and other users can read it; \
                 make it yours only (chmod 600 {file})"
            ));
        }
        out
    }

    /// Reads a config file's text, without the environment overrides.
    pub fn parse(s: &str) -> std::result::Result<Self, toml::de::Error> {
        toml::from_str(s)
    }

    pub fn provider_order(&self) -> Vec<String> {
        match &self.providers {
            Some(p) if !p.is_empty() => p.clone(),
            _ => provider::DEFAULT_ORDER
                .iter()
                .map(|s| s.to_string())
                .collect(),
        }
    }

    /// Seconds between checks: the command-line value, else the config, at least 2.
    pub fn poll_interval(&self, cli: Option<u64>) -> u64 {
        cli.or(self.poll_interval)
            .unwrap_or(DEFAULT_POLL_INTERVAL)
            .max(2)
    }

    pub fn push(&self) -> bool {
        self.push.unwrap_or(true)
    }

    pub fn timeout(&self) -> u64 {
        self.timeout.unwrap_or(180)
    }
}

/// The provider order: known ids, and at least one (`providers = []`
/// would quietly mean the default order).
fn check_providers(ids: &[String]) -> Result<()> {
    if ids.is_empty() {
        return Err(Error::Usage(
            "providers in the config is empty; list at least one provider, or remove the key for the default order".into(),
        ));
    }
    for id in ids {
        provider::get(id)?;
    }
    Ok(())
}

fn check_http_timeout(secs: u64, what: &str) -> Result<()> {
    if (1..=MAX_HTTP_TIMEOUT).contains(&secs) {
        Ok(())
    } else {
        Err(Error::Usage(format!(
            "{what} must be from 1 to {MAX_HTTP_TIMEOUT} seconds, got {secs}"
        )))
    }
}

/// Whether users other than the owner may read `path` (always false where
/// there are no Unix permissions: on Windows the config is in the user's
/// own profile).
fn readable_by_others(path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o044 != 0)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

fn env_u64(key: &str) -> Result<Option<u64>> {
    match std::env::var(key) {
        Ok(v) => v
            .parse()
            .map(Some)
            .map_err(|_| Error::Usage(format!("{key} must be a number of seconds, got {v:?}"))),
        Err(_) => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_keys_load_with_a_warning() {
        let cfg =
            Config::parse("poll_interval = 7\nhttp_timeuot = 3\n[gui]\ntray = true\n").unwrap();
        assert_eq!(cfg.poll_interval(None), 7);
        assert_eq!(
            cfg.warnings(),
            [
                "tmpmail: unknown key \"gui\" in the config, ignored",
                "tmpmail: unknown key \"http_timeuot\" in the config, ignored"
            ]
        );
        assert!(
            Config::parse("push = true\n")
                .unwrap()
                .warnings()
                .is_empty()
        );
    }

    #[test]
    fn known_keys_stay_strict() {
        for bad in [
            "poll_interval = \"5\"",
            "poll_interval = -1",
            "push = 1",
            "providers = \"mailtm\"",
            "providers = [1]",
            "http_timeout = 2.5",
            "browser = false",
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
        let err = Config::parse("http_timeout = \"x\"\nfoo = 1\n").unwrap_err();
        assert!(err.to_string().contains("line 1"), "{err}");
    }

    #[test]
    fn an_empty_provider_list_is_refused() {
        assert!(check_providers(&[]).is_err());
        assert!(check_providers(&["mailtm".into()]).is_ok());
        assert!(check_providers(&["nope".into()]).is_err());
    }

    #[test]
    fn http_timeouts_are_bounded() {
        assert!(check_http_timeout(20, "x").is_ok());
        assert!(check_http_timeout(0, "x").is_err());
        assert!(check_http_timeout(u64::MAX, "x").is_err());
    }

    #[test]
    fn http_timeout_round_trips() {
        let cfg = Config::parse("http_timeout = 45\n").unwrap();
        assert_eq!(cfg.http_timeout, Some(45));
        assert!(cfg.warnings().is_empty());
        let text = format!("http_timeout = {}\n", cfg.http_timeout.unwrap());
        assert_eq!(Config::parse(&text).unwrap().http_timeout, Some(45));
    }

    #[test]
    fn api_keys_are_checked_and_never_printed() {
        let cfg = Config::parse("tempmail_lol_key = \"tempmail.20260101.abc\"\n").unwrap();
        let key = cfg.tempmail_lol_key.as_ref().unwrap();
        assert_eq!(key.expose(), "tempmail.20260101.abc");
        assert!(cfg.warnings().is_empty());
        let debug = format!("{cfg:?}");
        assert!(!debug.contains("20260101"), "{debug}");
        // Checked by `load`, which doesn't quote it (a TOML error would).
        assert!(ApiKey::new("a b").is_err());
        assert!(ApiKey::new("a\nb").is_err());
        assert!(!ApiKey::new("secret\u{7}x").unwrap_err().contains("secret"));
        assert!(Config::parse("tempmail_lol_key = 1\n").is_err());
        assert_eq!(ApiKey::new("  ").unwrap(), None);
        assert!(
            Config::parse("tempmail_lol_key = \"\"\n")
                .unwrap()
                .tempmail_lol_key
                .is_none()
        );
        assert_eq!(ApiKey::new(" k ").unwrap().unwrap().expose(), "k");
    }

    #[test]
    fn a_toml_error_on_the_key_line_hides_the_key() {
        let err = Config::parse("push = true\ntempmail_lol_key = tempmail.2026.secret\n")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("secret"),
            "the case this guards against: {err}"
        );
        let shown = hide_key_lines(&err);
        assert!(!shown.contains("secret"), "{shown}");
        assert!(shown.contains("(line hidden"), "{shown}");
    }

    #[test]
    fn a_key_line_in_any_shape_is_hidden() {
        for line in [
            "2 | tempmail_lol_key: \"tempmail.2026.secret\"",
            "2 | tempmail_lol_key \"tempmail.2026.secret\"",
            "2 | TEMPMAIL_LOL_KEY = secret",
            "2 | tempmail_lol_api_key = secret",
            "2 | api_key = \"tempmail.2026.secret\"",
            "2 | api_key = \"tempmail.2026.ab:secret\"",
            "2 | tempmail_lol_key = secret  # https://tempmail.lol/account",
            "2 | tmpmail_lol_key = secret",
            "2 | tempmail_lol_key \"tempmail.2026.AbCd12==secret\"",
            "2 | tempmail_lol = secret",
        ] {
            let shown = hide_key_lines(&format!("TOML parse error\n{line}\n  |  ^"));
            assert!(!shown.contains("secret"), "{shown}");
            assert!(shown.contains("2 | (line hidden"), "{shown}");
        }
        assert_eq!(hide_key_lines("push = true"), "push = true");
        // Safe lines that name tempmail.lol are hidden too: no guessing.
        let providers = "2 | providers = [\"tempmail_lol\" \"mailtm\"]";
        assert_eq!(
            hide_key_lines(providers),
            "2 | (line hidden: it may hold your tempmail.lol key)"
        );
        let bare = "invalid type: string \"tempmail.2026.secret\"";
        assert!(!hide_key_lines(bare).contains("secret"));
    }

    #[cfg(unix)]
    #[test]
    fn a_key_in_a_file_others_can_read_is_warned_about() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "tempmail_lol_key = \"k\"\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(readable_by_others(&path));
        let cfg = Config {
            exposed_key: true,
            source: Some(path.clone()),
            ..Config::default()
        };
        assert!(
            cfg.warnings()[0].contains("chmod 600"),
            "{:?}",
            cfg.warnings()
        );
        assert!(cfg.new_warnings(&cfg).is_empty());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(!readable_by_others(&path));
    }

    #[test]
    fn parses_every_key() {
        let cfg = Config::parse(
            "providers = [\"mailtm\"]\npoll_interval = 7\npush = false\nhttp_timeout = 30\n",
        )
        .unwrap();
        assert_eq!(cfg.provider_order(), ["mailtm"]);
        assert_eq!(cfg.poll_interval(None), 7);
        assert!(!cfg.push());
        assert_eq!(cfg.http_timeout, Some(30));
        let empty = Config::parse("").unwrap();
        assert_eq!(empty.http_timeout, None);
        assert_eq!(empty.poll_interval(None), 5);
    }
}
