use std::env;
use std::path::{Path, PathBuf};

use chrono_tz::Tz;
use url::Url;

use crate::errors::ConfigError;

/// Hourly at :05. Six fields — `tokio-cron-scheduler` requires seconds.
pub const DEFAULT_CRON: &str = "0 5 * * * *";
const DEFAULT_DB_PATH: &str = "./data/watchpost.db";
const DEFAULT_HOST: &str = "127.0.0.1";
const DEFAULT_PORT: u16 = 8080;
const DEFAULT_LOG: &str = "info";
const DEFAULT_GITHUB_API_BASE: &str = "https://api.github.com";
/// The API host whose repositories have a page under
/// [`DEFAULT_GITHUB_PAGE_BASE`].
const GITHUB_API_HOST: &str = "api.github.com";
/// Where public package pages are scraped from (container pull counts).
/// Constant on purpose: the page layout is GitHub.com's, so a GitHub
/// Enterprise API base gets no equivalent here, and no env var reads it.
const DEFAULT_GITHUB_PAGE_BASE: &str = "https://github.com";
/// Display zone for user-facing instants. UTC keeps an install that sets
/// nothing rendering exactly as it did before this setting existed.
const DEFAULT_TZ: &str = "UTC";

#[derive(Debug, Clone)]
pub struct Config {
    /// The token `WATCHPOST_GITHUB_TOKEN` supplied, if any. `None` is a normal
    /// state, not a fatal one: an install that has never been given a token
    /// boots into the setup page, and the token it saves lives in the database
    /// instead. This field is only ever the environment's answer —
    /// [`resolve_token`] decides which token the process actually uses.
    pub github_token: Option<String>,
    /// The expression `WATCHPOST_CRON` supplied, if any.
    ///
    /// `Option`, unlike every other setting here, and load-bearing: the
    /// settings page offers no interval form when the environment owns the
    /// schedule, so "unset" and "set to the default" have to be
    /// distinguishable. Filling the default in here would erase that
    /// difference.
    ///
    /// Collection, the stored day keys and this expression are deliberately
    /// UTC — GitHub aggregates traffic per UTC day, so those buckets have to
    /// stay UTC to mean anything.
    pub cron_schedule: Option<String>,
    pub db_path: PathBuf,
    pub host: String,
    pub port: u16,
    pub log_level: String,
    pub github_api_base: Url,
    /// Base for scraping public package pages (container pull counts) and for
    /// the repo page's link. [`DEFAULT_GITHUB_PAGE_BASE`] when the API base is
    /// GitHub.com's own; only tests point it at a mock server.
    ///
    /// `None` on any other API base, which is GitHub Enterprise. Falling back
    /// to github.com there would send it the names of private repositories
    /// every cycle, and store the pull count of whatever public repo happens
    /// to share the name.
    pub github_page_base: Option<Url>,
    /// Zone the UI formats instants in. Display only: collection, the stored
    /// day keys and the schedule are deliberately not affected, for the reason
    /// [`Config::cron_schedule`] gives.
    pub timezone: Tz,
}

/// Load the nearest `.env`, from the working directory upwards, into the
/// environment. No file at all is the normal case and not an error.
///
/// The search is done here rather than by `dotenvy::dotenv`, which says neither
/// which file it read nor where in it the parse failed, and a warning that
/// names neither leaves the reader with nothing to fix.
pub fn load_dotenv() -> Result<(), ConfigError> {
    let found = env::current_dir().ok().and_then(|dir| {
        dir.ancestors()
            .map(|d| d.join(".env"))
            .find(|p| p.is_file())
    });
    match found {
        Some(path) => load_env_file(&path),
        None => Ok(()),
    }
}

/// Load `path`, keeping any variable the environment already sets.
///
/// `dotenvy` stops at the first line it cannot parse, so every setting after
/// it is lost as well: that is what the error has to say. Its own text is
/// never repeated, because it quotes the line, and the line can be the token.
fn load_env_file(path: &Path) -> Result<(), ConfigError> {
    use dotenvy::Error;

    dotenvy::from_path(path).or_else(|e| match e {
        Error::Io(io) if io.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Error::Io(io) => Err(ConfigError::EnvFileUnread {
            path: path.to_owned(),
            kind: io.kind(),
        }),
        _ => Err(ConfigError::EnvFileLine {
            path: path.to_owned(),
            line: first_bad_line(&std::fs::read_to_string(path).unwrap_or_default()),
        }),
    })
}

/// The 1-based number of the line `dotenvy` stops at.
///
/// Its error carries an offset within the line but not which line it was. A
/// quoted value can span lines, so parsing each line alone would blame the
/// middle of a good one; the line after the longest prefix that still parses
/// is the one that broke it. A byte order mark goes first, as `dotenvy` skips
/// one when it loads a file but not when it reads the text it is given here.
fn first_bad_line(text: &str) -> usize {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    (1..=lines.len())
        .rev()
        .find(|&n| dotenvy::from_read_iter(lines[..n].concat().as_bytes()).all(|item| item.is_ok()))
        .unwrap_or(0)
        + 1
}

const API_BASE_VAR: &str = "WATCHPOST_GITHUB_API_BASE";
const TZ_VAR: &str = "WATCHPOST_TZ";

impl Config {
    pub fn from_env() -> Result<Config, ConfigError> {
        // Absent is not an error — it is the install that has not been set up
        // yet, and the setup page is where it goes.
        let github_token = var("WATCHPOST_GITHUB_TOKEN");

        let cron_schedule = var("WATCHPOST_CRON");

        let db_path =
            var("WATCHPOST_DB_PATH").map_or_else(|| PathBuf::from(DEFAULT_DB_PATH), PathBuf::from);

        let host = var("WATCHPOST_HOST").unwrap_or_else(|| DEFAULT_HOST.to_string());

        let port = match var("WATCHPOST_PORT") {
            Some(raw) => raw.parse::<u16>().map_err(|e| ConfigError::BadValue {
                var: "WATCHPOST_PORT".to_string(),
                msg: e.to_string(),
            })?,
            None => DEFAULT_PORT,
        };

        let log_level = var("WATCHPOST_LOG").unwrap_or_else(|| DEFAULT_LOG.to_string());

        let github_api_base = parse_api_base(
            &var(API_BASE_VAR).unwrap_or_else(|| DEFAULT_GITHUB_API_BASE.to_string()),
        )?;

        // Same normalization as the API base so `Url::join` behaves; the
        // input is a constant, so the error path cannot fire.
        let github_page_base = if github_api_base.host_str() == Some(GITHUB_API_HOST) {
            Some(parse_api_base(DEFAULT_GITHUB_PAGE_BASE)?)
        } else {
            None
        };

        // Fatal rather than a fallback, unlike WATCHPOST_CRON: a cron typo is
        // visible as "collection never ran", but a timezone typo silently
        // renders UTC — indistinguishable from the setting working.
        let timezone = var(TZ_VAR)
            .unwrap_or_else(|| DEFAULT_TZ.to_string())
            .parse::<Tz>()
            .map_err(|e| ConfigError::BadValue {
                var: TZ_VAR.to_string(),
                msg: e.to_string(),
            })?;

        Ok(Config {
            github_token,
            cron_schedule,
            db_path,
            host,
            port,
            log_level,
            github_api_base,
            github_page_base,
            timezone,
        })
    }

    pub fn redacted_summary(&self) -> String {
        let token_summary = match &self.github_token {
            None => "unset".to_string(),
            Some(t) => format!("set (…{}, {} chars)", token_last4(t), t.len()),
        };

        format!(
            "github_token={token_summary} cron_schedule={} db_path={} host={} port={} log_level={} github_api_base={} timezone={}",
            self.cron_schedule.as_deref().unwrap_or("unset"),
            self.db_path.display(),
            self.host,
            self.port,
            self.log_level,
            self.github_api_base,
            self.timezone.name()
        )
    }
}

/// One setting from the environment, trimmed, with a blank one read as unset.
///
/// Blank is what `VAR=` in a `.env` file, an empty secrets file or a compose
/// default that expands to nothing leaves behind, and none of those is a
/// choice. Taking it literally does real harm: SQLite opens an empty path as a
/// private temporary database that vanishes on exit, a blank cron expression
/// claims the schedule from the settings page, and a blank token only moves
/// the failure to the first 401.
fn var(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|raw| raw.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Where the token in use came from.
///
/// The distinction is what the settings page needs: an environment-supplied
/// token cannot be replaced from a browser, because the next boot would read
/// the environment again and overwrite whatever was saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenSource {
    Env,
    Database,
    Unset,
}

/// The last four characters of a token — the only part of it any surface
/// outside the GitHub client is allowed to show.
pub fn token_last4(token: &str) -> String {
    token
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

/// Pick the token to run with.
///
/// The environment wins. It is the deployment's own statement of intent, it
/// survives a lost database, and a compose file that sets it would otherwise
/// silently disagree with a value saved from a browser.
pub fn resolve_token(env: Option<&str>, stored: Option<String>) -> (Option<String>, TokenSource) {
    match (env, stored) {
        (Some(t), _) => (Some(t.to_owned()), TokenSource::Env),
        (None, Some(t)) => (Some(t), TokenSource::Database),
        (None, None) => (None, TokenSource::Unset),
    }
}

/// Parse an API base, keeping out what the client could never fetch and
/// normalizing the path to end in `/`.
///
/// The trailing slash is load-bearing. [`Url::join`] replaces the last path
/// segment, so a GitHub Enterprise base of `https://ghe.example/api/v3` joined
/// with `user/repos` gives `https://ghe.example/api/user/repos` — every request
/// 404s and nothing in the config looks wrong.
fn parse_api_base(raw: &str) -> Result<Url, ConfigError> {
    let bad = |msg: String| ConfigError::BadValue {
        var: API_BASE_VAR.to_string(),
        msg,
    };
    let mut url = Url::parse(raw).map_err(|e| bad(e.to_string()))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(bad(format!("scheme {} is not http or https", url.scheme())));
    }
    if !url.path().ends_with('/') {
        let with_slash = format!("{}/", url.path());
        url.set_path(&with_slash);
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every assignment `.env.example` suggests, with its comment mark removed.
    fn example_assignments() -> String {
        include_str!("../.env.example")
            .lines()
            .map(|line| line.trim_start_matches('#'))
            .filter(|line| line.starts_with("WATCHPOST_") || line.starts_with('P'))
            .filter(|line| line.contains('='))
            .map(|line| format!("{line}\n"))
            .collect()
    }

    /// The unquoted cron example broke its own file: uncommenting it lost every
    /// setting below it.
    #[test]
    fn every_line_the_example_env_file_suggests_parses() {
        let text = example_assignments();
        let parsed: Vec<(String, String)> = dotenvy::from_read_iter(text.as_bytes())
            .collect::<Result<_, _>>()
            .expect("an example line does not parse");

        assert_eq!(parsed.len(), text.lines().count(), "{text}");
        assert!(
            parsed.contains(&("WATCHPOST_CRON".to_owned(), DEFAULT_CRON.to_owned())),
            "{parsed:?}"
        );
    }

    /// Runs `load_env_file` over `text` with the variables it may set scoped
    /// to the call, and returns what `WATCHPOST_TZ` ended up as.
    fn load(text: &str) -> (Result<(), ConfigError>, Option<String>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        std::fs::write(&path, text).unwrap();
        temp_env::with_vars_unset(["WATCHPOST_GITHUB_TOKEN", "WATCHPOST_CRON", TZ_VAR], || {
            (load_env_file(&path), var(TZ_VAR))
        })
    }

    #[test]
    fn a_malformed_env_file_names_its_line_and_never_quotes_it() {
        let (result, tz) = load(
            "# comment\nWATCHPOST_GITHUB_TOKEN=ghp_SECRET one two\nWATCHPOST_TZ=Europe/Madrid\n",
        );
        let err = result.expect_err("an unquoted value with spaces does not parse");

        let text = err.to_string();
        assert!(text.contains(".env"), "{text}");
        assert!(text.contains("line 2 "), "{text}");
        assert!(text.contains("after it"), "{text}");
        assert!(!text.contains("ghp_SECRET"), "the token leaked: {text}");
        assert_eq!(tz, None, "the message must be true: nothing after it loads");
    }

    #[test]
    fn a_quoted_value_over_several_lines_is_not_mistaken_for_the_bad_line() {
        let text = "WATCHPOST_LOG=\"a\nb\nc\"\n\nWATCHPOST_CRON=0 5 * * * *\nWATCHPOST_TZ=UTC\n";
        assert_eq!(first_bad_line(text), 5);
        assert_eq!(first_bad_line(&format!("\u{feff}{text}")), 5);
    }

    #[test]
    fn a_well_formed_env_file_loads_and_an_absent_one_is_not_an_error() {
        let (result, tz) =
            load("WATCHPOST_CRON=\"0 5 * * * *\" # cron\nWATCHPOST_TZ=Europe/Madrid\n");
        result.unwrap();
        assert_eq!(tz.as_deref(), Some("Europe/Madrid"));

        let dir = tempfile::tempdir().unwrap();
        load_env_file(&dir.path().join(".env")).unwrap();
    }

    fn base_env() -> Vec<(&'static str, Option<&'static str>)> {
        vec![("WATCHPOST_GITHUB_TOKEN", Some("ghp_test1234"))]
    }
    #[test]
    fn defaults_applied() {
        temp_env::with_vars(base_env(), || {
            let c = Config::from_env().unwrap();
            assert_eq!(c.port, 8080);
            assert_eq!(c.host, "127.0.0.1");
            assert_eq!(c.db_path, PathBuf::from("./data/watchpost.db"));
            assert_eq!(c.cron_schedule, None);
            assert_eq!(c.github_api_base.as_str(), "https://api.github.com/");
            assert_eq!(
                c.github_page_base.as_ref().map(Url::as_str),
                Some("https://github.com/")
            );
            assert_eq!(c.timezone, Tz::UTC);
        });
    }

    /// `Option` rather than a filled-in default: the settings page needs to
    /// know whether the environment claimed the schedule at all.
    #[test]
    fn an_environment_cron_is_kept_verbatim() {
        temp_env::with_vars(
            [
                ("WATCHPOST_GITHUB_TOKEN", Some("ghp_test1234")),
                ("WATCHPOST_CRON", Some("0 */10 * * * *")),
            ],
            || {
                let c = Config::from_env().unwrap();
                assert_eq!(c.cron_schedule.as_deref(), Some("0 */10 * * * *"));
                assert!(
                    c.redacted_summary()
                        .contains("cron_schedule=0 */10 * * * *")
                );
            },
        );
    }

    #[test]
    fn an_unset_cron_reads_as_unset_in_the_summary() {
        temp_env::with_vars(base_env(), || {
            assert!(
                Config::from_env()
                    .unwrap()
                    .redacted_summary()
                    .contains("cron_schedule=unset")
            );
        });
    }
    #[test]
    fn timezone_defaults_to_utc() {
        temp_env::with_vars(base_env(), || {
            assert_eq!(Config::from_env().unwrap().timezone, Tz::UTC);
        });
    }

    #[test]
    fn timezone_accepts_an_iana_name() {
        temp_env::with_vars(
            [
                ("WATCHPOST_GITHUB_TOKEN", Some("ghp_test1234")),
                ("WATCHPOST_TZ", Some("Europe/Madrid")),
            ],
            || {
                let c = Config::from_env().unwrap();
                assert_eq!(c.timezone, Tz::Europe__Madrid);
                assert!(c.redacted_summary().contains("timezone=Europe/Madrid"));
            },
        );
    }

    /// A typo must not silently fall back to UTC — that is the bug this whole
    /// setting exists to fix, and a quiet fallback reproduces it exactly.
    #[test]
    fn a_bad_timezone_is_fatal_rather_than_silently_utc() {
        temp_env::with_vars(
            [
                ("WATCHPOST_GITHUB_TOKEN", Some("ghp_test1234")),
                ("WATCHPOST_TZ", Some("Europe/Madrid/Nope")),
            ],
            || {
                let err = Config::from_env().expect_err("not an IANA zone");
                assert!(
                    matches!(&err, ConfigError::BadValue { var, .. } if var == TZ_VAR),
                    "{err}"
                );
            },
        );
    }

    /// Booting without a token is how an install reaches the setup page, so it
    /// has to be an ordinary state rather than a startup failure.
    #[test]
    fn a_missing_token_is_no_longer_a_config_error() {
        temp_env::with_var("WATCHPOST_GITHUB_TOKEN", None::<&str>, || {
            let c = Config::from_env().expect("boot must survive an unset token");
            assert_eq!(c.github_token, None);
            assert!(c.redacted_summary().contains("github_token=unset"));
        });
    }

    /// `WATCHPOST_DB_PATH=` used to open SQLite's private temporary database,
    /// which held everything until the restart that discarded it.
    #[test]
    fn a_blank_variable_reads_as_unset() {
        const VARS: [&str; 8] = [
            "WATCHPOST_GITHUB_TOKEN",
            "WATCHPOST_CRON",
            "WATCHPOST_DB_PATH",
            "WATCHPOST_HOST",
            "WATCHPOST_PORT",
            "WATCHPOST_LOG",
            API_BASE_VAR,
            TZ_VAR,
        ];
        // `Config` has no `PartialEq`; its `Debug` names every field.
        let config_with = |value: Option<&str>| {
            temp_env::with_vars(VARS.map(|name| (name, value)), || {
                format!("{:?}", Config::from_env().unwrap())
            })
        };
        let unset = config_with(None);
        for raw in ["", "   ", "\n"] {
            assert_eq!(config_with(Some(raw)), unset, "{raw:?}");
        }
    }

    /// A token of blanks is the shape a quoted `.env` line or an empty secrets
    /// file takes; it is missing, not present.
    #[test]
    fn a_blank_token_reads_as_unset() {
        for raw in ["", "   ", "\n"] {
            temp_env::with_var("WATCHPOST_GITHUB_TOKEN", Some(raw), || {
                assert_eq!(
                    Config::from_env().unwrap().github_token,
                    None,
                    "{raw:?} must not pass as a token"
                );
            });
        }
    }

    #[test]
    fn surrounding_whitespace_is_trimmed_off_the_token() {
        temp_env::with_var("WATCHPOST_GITHUB_TOKEN", Some(" ghp_test1234\n"), || {
            assert_eq!(
                Config::from_env().unwrap().github_token.as_deref(),
                Some("ghp_test1234")
            );
        });
    }

    #[test]
    fn the_environment_wins_over_a_stored_token() {
        let (token, source) = resolve_token(Some("ghp_env"), Some("ghp_db".to_owned()));
        assert_eq!(token.as_deref(), Some("ghp_env"));
        assert_eq!(source, TokenSource::Env);
    }

    #[test]
    fn a_stored_token_is_used_when_the_environment_is_silent() {
        let (token, source) = resolve_token(None, Some("ghp_db".to_owned()));
        assert_eq!(token.as_deref(), Some("ghp_db"));
        assert_eq!(source, TokenSource::Database);

        let (token, source) = resolve_token(None, None);
        assert_eq!(token, None);
        assert_eq!(source, TokenSource::Unset);
    }

    #[test]
    fn the_hint_is_the_last_four_characters_and_nothing_else() {
        assert_eq!(token_last4("ghp_abcd1234"), "1234");
        // Shorter than four characters is not a real token, but it must not
        // panic or reveal more than it has.
        assert_eq!(token_last4("ab"), "ab");
        assert_eq!(token_last4(""), "");
    }

    #[test]
    fn api_base_must_be_http_or_https() {
        temp_env::with_vars(
            [
                ("WATCHPOST_GITHUB_TOKEN", Some("ghp_test1234")),
                ("WATCHPOST_GITHUB_API_BASE", Some("ftp://ghe.example/api")),
            ],
            || {
                let err = Config::from_env().expect_err("ftp is not fetchable");
                assert!(
                    matches!(&err, ConfigError::BadValue { var, .. } if var == API_BASE_VAR),
                    "{err}"
                );
            },
        );
    }

    #[test]
    fn api_base_is_rejected_when_it_is_not_a_url() {
        temp_env::with_vars(
            [
                ("WATCHPOST_GITHUB_TOKEN", Some("ghp_test1234")),
                ("WATCHPOST_GITHUB_API_BASE", Some("ghe.example/api")),
            ],
            || {
                assert!(matches!(
                    Config::from_env(),
                    Err(ConfigError::BadValue { .. })
                ));
            },
        );
    }

    /// The join is the whole point of the normalization: without the trailing
    /// slash `Url::join` drops `v3` and every request goes to the wrong path.
    #[test]
    fn api_base_gets_a_trailing_slash_so_paths_join_below_it() {
        temp_env::with_vars(
            [
                ("WATCHPOST_GITHUB_TOKEN", Some("ghp_test1234")),
                (
                    "WATCHPOST_GITHUB_API_BASE",
                    Some("https://ghe.example/api/v3"),
                ),
            ],
            || {
                let base = Config::from_env().unwrap().github_api_base;
                assert_eq!(base.as_str(), "https://ghe.example/api/v3/");
                assert_eq!(
                    base.join("user/repos").unwrap().as_str(),
                    "https://ghe.example/api/v3/user/repos"
                );
            },
        );
    }

    /// github.com is told nothing about repositories that live elsewhere: the
    /// name of a private one is itself private.
    #[test]
    fn an_enterprise_api_base_has_no_page_base() {
        temp_env::with_var(API_BASE_VAR, Some("https://ghe.example/api/v3"), || {
            assert_eq!(Config::from_env().unwrap().github_page_base, None);
        });
    }

    #[test]
    fn redacted_summary_hides_token() {
        temp_env::with_vars(base_env(), || {
            let s = Config::from_env().unwrap().redacted_summary();
            assert!(!s.contains("ghp_test1234"));
            assert!(s.contains("set"));
        });
    }
}
