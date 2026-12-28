use std::fs;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

use super::storage::MB;
use super::{Done, Fail};
use crate::file::beside;
use crate::email::{Mailer, Settings};
use crate::flow::fair::Limits;
use crate::flow::gate::Gate;
use crate::net::{Client, Dialer, Secure};
use crate::store::Private;
use crate::teams::{self, Own};

const TELEGRAM: &str = "https://api.telegram.org";

#[derive(Debug, Clone)]
pub(super) struct Config {
    /// Where it was read.
    file: PathBuf,
    pub door: String,
    telegram: String,
    pub tor: Option<SocketAddr>,
    pub data_dir: PathBuf,
    pub key_file: PathBuf,
    pub marker_file: PathBuf,
    pub socket: PathBuf,
    pub limits: Limits,
    pub budget: u64,
    pub min_free: Option<u64>,
    pub email: Option<Email>,
    pub teams: Option<Teams>,
}

#[derive(Debug, Clone)]
pub(super) struct Teams {
    pub own: Own,
    pub listen: Listen,
    /// The host of the public address.
    public: String,
    /// None selects the app certificate, whose expiry comes from the certificate itself.
    pub secret_ends: Option<time::OffsetDateTime>,
    /// Another Microsoft on this machine.
    microsoft: Option<String>,
    /// The operator knows that this never ran with Microsoft.
    pub trial: bool,
}

#[derive(Debug, Clone)]
pub(super) enum Listen {
    Tcp(SocketAddr),
    Unix(PathBuf),
}

#[derive(Debug, Clone)]
pub(super) struct Email {
    pub settings: Settings,
    smtp: String,
    /// Another authority for the mail server's certificate.
    authority: Option<PathBuf>,
    /// The operator knows that this never ran with a real mail server.
    pub trial: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    door: String,
    telegram: Option<String>,
    tor: String,
    data_dir: PathBuf,
    key_file: PathBuf,
    marker_file: Option<PathBuf>,
    socket: Option<PathBuf>,
    #[serde(default)]
    limits: RawLimits,
    #[serde(default)]
    storage: RawStorage,
    email: Option<RawEmail>,
    teams: Option<RawTeams>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTeams {
    tenant: String,
    app: String,
    listen: String,
    public: String,
    secret_ends: Option<String>,
    #[serde(default)]
    certificate: bool,
    /// The client secret goes there, so only the tests' build knows it.
    #[cfg(feature = "testing")]
    microsoft: Option<String>,
    #[serde(default)]
    trial: bool,
}

impl RawTeams {
    fn read(self) -> Result<Teams, String> {
        let own = Own::of(&format!("{}/{}", self.tenant, self.app));
        let listen = if self.listen.starts_with('/') {
            // the longest name the system takes for a socket
            let path = PathBuf::from(&self.listen);
            (path.file_name().is_some() && self.listen.len() <= 107).then_some(Listen::Unix(path))
        } else {
            self.listen.parse().ok().filter(|a: &SocketAddr| a.ip().is_loopback() && a.port() > 0).map(Listen::Tcp)
        };
        let secret_ends = match (self.certificate, self.secret_ends) {
            (true, None) => None,
            (false, Some(day)) => Some(time::OffsetDateTime::parse(&format!("{day}T00:00:00Z"),
                &time::format_description::well_known::Rfc3339).map_err(|_| "teams.secret_ends: a day is needed, like 2027-12-31")?),
            _ => return Err("teams: choose certificate = true or secret_ends".into()),
        };
        Ok(Teams {
            own: own.ok_or("teams: tenant and app are ids like 11111111-2222-4333-8444-555555555555, in lower case")?,
            listen: listen.ok_or("teams.listen: a loopback address and port, like 127.0.0.1:3978, or the path of a socket")?,
            public: self.public.strip_suffix(teams::PATH).ok_or(PUBLIC)?.to_owned(),
            secret_ends,
            #[cfg(feature = "testing")]
            microsoft: self.microsoft,
            #[cfg(not(feature = "testing"))]
            microsoft: None,
            trial: self.trial,
        })
    }
}

const PUBLIC: &str = "teams.public: the address Microsoft calls is needed, like https://bot.example.org/api/messages";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEmail {
    address: String,
    display_name: String,
    subject: String,
    closing: String,
    smtp: String,
    reply_to: Option<String>,
    bounces: Option<String>,
    /// The password goes to whom it vouches for, so only the tests' build knows it.
    #[cfg(feature = "testing")]
    authority: Option<PathBuf>,
    #[serde(default)]
    trial: bool,
}

#[cfg(feature = "testing")]
fn authority(file: &Path) -> Result<rustls::RootCertStore, String> {
    let mut roots = rustls::RootCertStore::empty();
    let der = std::fs::read(file).map_err(|e| format!("email.authority: {e}"))?;
    roots.add(der.into()).map_err(|_| "email.authority: not a certificate")?;
    Ok(roots)
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStorage {
    budget_mb: Option<u64>,
    min_free_mb: Option<u64>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLimits {
    open: Option<usize>,
    per_minute: Option<usize>,
    per_hour: Option<usize>,
    polls_per_minute: Option<usize>,
}

impl Config {
    pub fn load(path: &Path) -> Done<Config> {
        let text = fs::read_to_string(path)
            .map_err(|e| Fail::io(format!("config {}", path.display()), e))?;
        let mut config = Config::read(&text).map_err(|e| Fail::operator(format!("config: {e}")))?;
        config.file = path.to_owned();
        config.check_places()?;
        Ok(config)
    }

    /// Nothing the bridge writes may be another file it needs, by whatever name. A link to a
    /// directory that does not exist yet stands for itself, so setup asks again.
    pub fn check_places(&self) -> Done<()> {
        self.apart().map_err(|e| Fail::operator(format!("config: {e}")))
    }

    fn apart(&self) -> Result<(), String> {
        let places = [
            ("the config", self.file.clone()),
            ("key_file", self.key_file.clone()),
            ("marker_file", self.marker_file.clone()),
            ("marker_file's lock file", beside(&self.marker_file, ".lock")),
            ("socket", self.socket.clone()),
            ("socket's lock file", beside(&self.socket, ".lock")),
        ];
        let mut places = places.map(|(name, path)| (name, real(&path))).to_vec();
        if let Some(Teams { listen: Listen::Unix(path), .. }) = &self.teams {
            places.extend([("teams.listen", real(path)), ("teams.listen's lock file", real(&beside(path, ".lock")))]);
        }
        for (i, (name, path)) in places.iter().enumerate() {
            if let Some((other, _)) = places[..i].iter().find(|(_, p)| p == path) {
                return Err(format!("{other} and {name} are the same file"));
            }
        }
        if real(&self.marker_file).starts_with(real(&self.data_dir)) {
            return Err("marker_file must lie outside data_dir".into());
        }
        Ok(())
    }

    /// The error quotes no value: a secret may stand in the wrong place.
    fn read(text: &str) -> Result<Config, String> {
        let raw: Raw = toml::from_str(text).map_err(|e| {
            let line = e.span().map_or(1, |s| text[..s.start.min(text.len())].matches('\n').count() + 1);
            let named = ["unknown field", "missing field"].iter().any(|w| e.message().starts_with(w));
            match e.message().split(',').next().filter(|_| named) {
                Some(what) if what.starts_with("missing") => what.to_owned(),
                Some(what) if !what.contains("mrk_") && !what.contains(':') => format!("line {line}: {what}"),
                _ => format!("line {line} is not valid"),
            }
        })?;
        let bytes = |mb: u64| mb.checked_mul(MB).ok_or("storage value too large");
        let budget = bytes(raw.storage.budget_mb.unwrap_or(10240))?;
        if budget < 100 * MB {
            return Err("storage.budget_mb: at least 100 is needed".into());
        }
        let min_free = raw.storage.min_free_mb.map(bytes).transpose()?;
        let default = Limits::default();
        let limits = Limits {
            open: raw.limits.open.unwrap_or(default.open),
            per_minute: raw.limits.per_minute.unwrap_or(default.per_minute),
            per_hour: raw.limits.per_hour.unwrap_or(default.per_hour),
            polls_per_minute: raw.limits.polls_per_minute.unwrap_or(default.polls_per_minute),
        };
        limits.check().map_err(|e| format!("limits: {e}"))?;
        for (name, limit) in [("per_minute", limits.per_minute), ("per_hour", limits.per_hour)] {
            if limit == 0 {
                return Err(format!("limits.{name}: at least 1 is needed"));
            }
        }
        Gate::new(limits.polls_per_minute).map_err(|e| format!("limits: {e}"))?;
        let tor = match raw.tor.as_str() {
            "off" => None,
            addr => Some(addr.parse().map_err(|_| "tor: the IP address and port of its SOCKS proxy, or \"off\"")?),
        };
        let marker_file = raw.marker_file.unwrap_or_else(|| beside(&raw.key_file, ".state"));
        let config = Config {
            file: PathBuf::new(),
            door: raw.door,
            telegram: raw.telegram.unwrap_or_else(|| TELEGRAM.into()),
            tor,
            socket: raw.socket.unwrap_or_else(|| raw.data_dir.join("control.sock")),
            data_dir: raw.data_dir,
            key_file: raw.key_file,
            marker_file,
            limits,
            budget,
            min_free,
            email: raw.email.map(|e| Email {
                settings: Settings {
                    address: e.address, display_name: e.display_name, subject: e.subject, closing: e.closing,
                    reply_to: e.reply_to, bounces: e.bounces,
                },
                smtp: e.smtp,
                #[cfg(feature = "testing")]
                authority: e.authority,
                #[cfg(not(feature = "testing"))]
                authority: None,
                trial: e.trial,
            }),
            teams: raw.teams.map(RawTeams::read).transpose()?,
        };
        if config.email.is_some() && config.teams.is_some() { return Err("only one of [email] and [teams] is possible".into()); }
        let paths = [("data_dir", &config.data_dir), ("key_file", &config.key_file), ("marker_file", &config.marker_file), ("socket", &config.socket)];
        for (name, path) in paths {
            if !path.is_absolute() {
                return Err(format!("{name}: an absolute path is needed"));
            }
        }
        config.door_client()?;
        config.telegram_client()?;
        if let Some(email) = &config.email {
            match email.settings.wrong() {
                Some("closing") => return Err("email.closing: one line of 10 to 300 characters is needed".into()),
                Some(name) => return Err(format!("email.{name}: not a value a mail can carry")),
                None => drop(config.mailer(Private::new(""))?),
            }
        }
        if let Some(t) = &config.teams {
            for host in [teams::LOGIN_AT, teams::SERVICE_AT, teams::KEYS_AT] { config.microsoft_client(t, host)?; }
            config.public_client(t)?;
        }
        Ok(config)
    }

    pub fn door_client(&self) -> Result<Client, String> {
        let client = Some(&self.door).filter(|d| d.starts_with("http://")).map(|d| Client::new(d, Dialer::loopback()));
        match client {
            Some(Ok(client)) => Ok(client),
            _ => Err("door: http:// and a loopback address are needed, like http://127.0.0.1:4050".into()),
        }
    }

    /// What the messenger's secret is called where it is asked for.
    pub fn credential(&self) -> &'static str {
        if self.email.is_some() { "Mailbox password" } else if self.teams.is_some() { "Client secret" } else { "Bot token" }
    }

    fn dialer(&self) -> Result<Dialer, String> {
        self.tor.map_or_else(|| Ok(Dialer::direct()), Dialer::tor).map_err(|e| format!("tor: {e}"))
    }

    /// The way to one of Microsoft's hosts, or to what stands for all of them on this machine.
    pub fn microsoft_client(&self, t: &Teams, host: &str) -> Result<Client, String> {
        let refused = || "teams.microsoft: only without Tor, http:// and a loopback address".to_owned();
        match &t.microsoft {
            Some(own) if self.tor.is_none() && own.starts_with("http://") => Client::new(own, Dialer::loopback()).map_err(|_| refused()),
            Some(_) => Err(refused()),
            None => Client::new(host, self.dialer()?).map_err(|e| format!("teams: {e}")),
        }
    }

    /// The way Microsoft comes, from outside.
    pub fn public_client(&self, t: &Teams) -> Result<Client, String> {
        let secure = t.public.starts_with("https://") || t.microsoft.is_some();
        let client = Some(&t.public).filter(|_| secure).map(|p| Client::new(p, self.dialer()?).map_err(|_| PUBLIC.to_owned()));
        client.unwrap_or_else(|| Err(PUBLIC.into()))
    }

    /// The way to the mailbox's own server, over Tor if it is configured.
    pub fn mailer(&self, password: Private) -> Result<Mailer, String> {
        let email = self.email.as_ref().ok_or("the section [email] is missing")?;
        let server = match &email.authority {
            #[cfg(feature = "testing")]
            Some(root) => Secure::trusting(&email.smtp, self.dialer()?, authority(root)?),
            _ => Secure::mail(&email.smtp, self.dialer()?),
        };
        let server = server.map_err(|_| "email.smtp: the server's name and port are needed, like mail.example.org:465")?;
        Ok(Mailer::new(server, Private::new(&email.settings.address), password))
    }

    /// Over Tor if it is configured. The token goes to Telegram, or to a Bot API server on
    /// this machine.
    pub fn telegram_client(&self) -> Result<Client, String> {
        let refused = || "telegram: only https://api.telegram.org, or without Tor http:// and a loopback address".to_owned();
        let dialer = match self.tor {
            _ if self.telegram != TELEGRAM => {
                if self.tor.is_some() || !self.telegram.starts_with("http://") {
                    return Err(refused());
                }
                Dialer::loopback()
            }
            Some(proxy) => Dialer::tor(proxy).map_err(|e| format!("tor: {e}"))?,
            None => Dialer::direct(),
        };
        Client::new(&self.telegram, dialer).map_err(|_| refused())
    }
}

/// Without links and dots, also if its end does not exist yet.
pub(super) fn real(path: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    for part in path.components() {
        match part {
            Component::Normal(name) => out.push(name),
            Component::ParentDir => drop(out.pop()),
            _ => {}
        }
        out = fs::canonicalize(&out).unwrap_or(out);
    }
    out
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    const TEAMS: [(&str, &str); 5] = [
        ("tenant", "11111111-2222-4333-8444-555555555555"), ("app", "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee"),
        ("listen", "127.0.0.1:3978"), ("public", "https://bot.example.org/api/messages"), ("secret_ends", "2027-12-31"),
    ];

    fn with_teams(rows: &[(&str, &str)]) -> Result<Config, String> {
        let rows: String = rows.iter().map(|(name, value)| format!("{name} = \"{value}\"\n")).collect();
        Config::read(&format!("{}\n[teams]\n{rows}", include_str!("../../../../scripts/molt-bridge.example.toml")))
    }

    pub fn teams() -> Teams {
        with_teams(&TEAMS).expect("good").teams.expect("teams")
    }

    #[test]
    fn the_teams_section_is_judged_before_anything_starts() {
        let t = teams();
        assert_eq!((t.own.account().len(), t.secret_ends.expect("secret expiry").unix_timestamp(), t.trial), (73, 1_830_211_200, false));
        let mut socket = TEAMS;
        socket[2].1 = "/run/molt-bridge/teams.sock";
        assert!(matches!(with_teams(&socket).expect("socket").teams.expect("teams").listen, Listen::Unix(_)));
        let long = format!("/run/{}", "x".repeat(103));
        for (i, bad) in [
            (0, "11111111-2222-4333-8444-55555555555"), (1, "AAAAAAAA-bbbb-4ccc-8ddd-eeeeeeeeeeee"), (2, "0.0.0.0:3978"), (2, "192.0.2.1:3978"),
            (2, "127.0.0.1:0"), (2, "/"), (2, "/run/.."), (2, &long), (3, "https://bot.example.org/"), (3, "http://bot.example.org/api/messages"),
            (3, "https://bot.example.org/x/api/messages"), (4, "2027-02-30"), (4, "31.12.2027"),
        ] {
            let mut rows = TEAMS;
            rows[i].1 = bad;
            let error = with_teams(&rows).expect_err(bad);
            assert!(error.starts_with("teams"), "{error}");
        }
        for (i, (name, _)) in TEAMS.iter().enumerate() {
            let rows: Vec<_> = TEAMS.into_iter().enumerate().filter(|(n, _)| *n != i).map(|(_, row)| row).collect();
            assert!(with_teams(&rows).is_err(), "{name} left out");
        }
        // the example has Tor on, and the secret goes to Microsoft alone
        assert!(with_teams(&[&TEAMS[..], &[("microsoft", "http://127.0.0.1:1")]].concat()).is_err());
        assert!(with_teams(&[&TEAMS[..], &[("secret", "x")]].concat()).is_err());
    }

    #[test]
    fn storage_config() {
        let example = include_str!("../../../../scripts/molt-bridge.example.toml");
        let read = |s: &str| Config::read(&format!("{example}\n[storage]\n{s}"));
        assert!(read("budget_mb = 99").is_err());
        assert!(read("unknown = 1").is_err());
        assert_eq!(read("budget_mb = 100").expect("minimum").budget, 100 << 20);
        assert_eq!(read("").expect("defaults").min_free, None);
    }

    #[test]
    fn the_email_section_is_judged_before_anything_starts() {
        let example = include_str!("../../../../scripts/molt-bridge.example.toml");
        let good = [
            ("address", "office@example.org"), ("display_name", "Example"), ("subject", "Message from Example"),
            ("closing", "This address is not read."), ("smtp", "mail.example.org:465"),
        ];
        let read = |rows: &[(&str, &str)]| {
            let rows: String = rows.iter().map(|(name, value)| format!("{name} = \"{value}\"\n")).collect();
            Config::read(&format!("{example}\n[email]\n{rows}"))
        };
        assert_eq!(read(&good).expect("good").email.expect("email").settings.address, "office@example.org");
        assert!(Config::read(example).expect("without").email.is_none());
        for (i, (name, bad)) in [("address", "Office@Example.org"), ("display_name", ""), ("subject", " x"), ("closing", "short"), ("smtp", "mail.example.org")].iter().enumerate() {
            let mut rows = good;
            rows[i] = (name, bad);
            let error = read(&rows).expect_err(name);
            assert!(error.starts_with(&format!("email.{name}:")), "{error}");
            rows[i] = good[(i + 1) % good.len()];
            assert!(read(&rows).is_err(), "{name} left out");
        }
        for more in [("reply_to", "nobody"), ("bounces", "nobody"), ("imap", "mail.example.org:993")] {
            assert!(read(&[&good[..], &[more]].concat()).is_err(), "{more:?}");
        }
    }

    #[test]
    fn the_example_is_valid_and_uses_the_defaults() {
        let c = Config::read(include_str!("../../../../scripts/molt-bridge.example.toml")).expect("example");
        assert_eq!(c.limits, Limits::default());
        assert_eq!(c.telegram, TELEGRAM);
        assert!(c.tor.is_some());
        assert!(!c.marker_file.starts_with(&c.data_dir) && !c.key_file.starts_with(&c.data_dir));
    }
}
