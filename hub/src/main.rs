//! probe-hub: collects from monitor agents and serves the panel.
//!
//! No configuration is required to start. Everything beyond the listen address
//! and the database path is configured in the panel and stored in SQLite,
//! leaving no config file to track and no secrets in plaintext TOML.

/// Error text written for whoever reads the reply: the only error wording a
/// response may carry. `api::fail` answers an error with the outermost one in
/// its chain, and an error without one with a fixed message, logging the chain
/// in full; a file path, a SQL error or a library's wording stays in the log.
#[derive(Debug)]
pub struct Shown(pub String);

impl std::fmt::Display for Shown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// `anyhow::bail!` with a [`Shown`] message.
macro_rules! refuse {
    ($($arg:tt)*) => {
        return Err(anyhow::Error::msg($crate::Shown(format!($($arg)*))))
    };
}

mod agent_ws;
mod api;
mod auth;
mod clock;
mod db;
mod frontend;
mod notify;
mod rates;
mod smtp;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::Result;
use axum::extract::{Path, State};
use axum::http::{header, Extensions, HeaderMap, StatusCode, Version};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::Router;
use jiff::civil::Date;
use jiff::{Span, ZonedDateTime};
use tokio::signal::unix::{signal, SignalKind};
use tower_http::compression::Predicate;
use tracing::{info, warn};

use agent_ws::Agent;
use db::Db;

pub type Shared = Arc<App>;

pub struct App {
    pub db: Db,
    /// Every connected agent: its outbound channel, the session that opened it,
    /// and its latest report. A single map, since connectivity and current
    /// figures are one fact about a node rather than two. See `agent_ws`.
    pub agents: RwLock<HashMap<i64, Agent>>,
    /// Each node's newest traffic reading, booked about once a minute rather
    /// than with every report. Per node rather than per connection; see
    /// `agent_ws::file`.
    pub readings: Mutex<HashMap<i64, agent_ws::Reading>>,
    /// Last rendered node list per audience, `[public, admin]`, with the
    /// millisecond it was built. Shared by every browser stream so viewers do
    /// not multiply the query load. See `api::current`.
    pub snapshot: Mutex<[api::Frame; 2]>,
    pub throttle: auth::Throttle,
    /// Failed agent registrations, counted separately from failed sign-ins: the
    /// two have different threat models, and a batch install run with a stale
    /// key must not lock the operator out of the panel.
    pub registrations: auth::Throttle,
    pub http: reqwest::Client,
    /// Public base URL when `--site` was given, empty otherwise. In the default
    /// case the hub is reached at whatever ip:port the browser used and the
    /// panel falls back to its own origin. Behind a reverse proxy it must be
    /// set, or a loopback listener would place 127.0.0.1 in the install commands
    /// the panel builds.
    pub site: String,
    /// Where releases are fetched from when `--release-base` named one, empty
    /// otherwise. Written by the installer into the unit file, and the reason the
    /// panel's own `release_source` setting is read-only there: two answers to one
    /// question would drift apart with nothing saying which one a hub used.
    pub release_base: String,
    /// Alerts on their way out; see `notify::send`.
    pub notes: tokio::sync::mpsc::Sender<notify::Note>,
    /// The OIDC provider's endpoints, as last fetched, with the moment they may
    /// be asked again. `/api/auth/oidc` is anonymous, so an uncached discovery
    /// would make the hub a relay anyone can point at the provider; see
    /// `auth::discovery_for`.
    pub oidc: Mutex<Option<auth::Cached>>,
    /// The release source's last answer, as read from its `versions.json`. Filled
    /// when the panel asks or an agent is relayed, never on a timer, so a hub
    /// nobody opens makes no outbound request; see [`releases_now`].
    pub releases: Mutex<Releases>,
    /// When this process started. Read by `/api/health` and by nothing else: a
    /// checker outside the hub learns there what the hub cannot see about
    /// itself -- that it is the same process as the last check rather than one
    /// that came back between two of them. See `api::health`.
    pub started: std::time::Instant,
}

#[derive(Default, Clone, Debug, PartialEq)]
pub struct Releases {
    /// The second these were read, 0 before the first read.
    pub read_at: i64,
    /// The versions the release carries, without any leading `v`, empty where the
    /// lookup failed.
    pub hub: String,
    pub agent: String,
    /// The release's own name, shown but never joined into a URL: a mirror may
    /// relabel it, and an install must not depend on the label.
    pub tag: String,
    /// Where this release's assets are, from its `versions.json`; empty when the
    /// file does not say, which is every release published before the field
    /// existed and every GitHub-shaped source. See [`asset_base`].
    pub download: String,
    /// The source this answer came from. Kept so that a change of source
    /// invalidates it even where the panel's write did not get to clear it, and so
    /// that a read begun under the old source cannot land afterwards and be
    /// believed for the next six hours.
    pub source: String,
}

impl App {
    fn new(
        db: Db,
        site: String,
        release_base: String,
        notes: tokio::sync::mpsc::Sender<notify::Note>,
    ) -> Self {
        Self {
            db,
            agents: RwLock::default(),
            readings: Mutex::default(),
            snapshot: Mutex::default(),
            throttle: auth::Throttle::default(),
            registrations: auth::Throttle::default(),
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(15))
                .build()
                .expect("http client"),
            site,
            release_base,
            notes,
            oidc: Mutex::default(),
            releases: Mutex::default(),
            started: std::time::Instant::now(),
        }
    }

    #[cfg(test)]
    pub fn for_test(db: Db) -> Self {
        // Nothing delivers in tests; `notify::send` drops into the closed channel.
        Self::new(db, String::new(), String::new(), tokio::sync::mpsc::channel(1).0)
    }

    /// Whether the public page answers without a session. Off unless it was
    /// explicitly turned on: the page carries every node's location, traffic
    /// and latency, which is a ready-made inventory of the fleet for whoever
    /// asks. A hub whose owner wants it public says so once, in the panel.
    pub fn public_page(&self) -> bool {
        self.db.get("public_page").as_deref() == Some("on")
    }

    /// The address this hub knows itself by, empty when it knows of none.
    ///
    /// Two ways to give it, and the command line wins when both are given: a
    /// flag on the process is the more explicit statement of intent, it is what
    /// the unit file carries across upgrades, and it is what the startup log
    /// prints. The panel's own setting exists for the deployment that has a
    /// domain and no wish to reinstall for it -- the hub cannot reconstruct the
    /// address from the request, which is why it has to be told either way.
    ///
    /// Read through `Db`, so every caller sees a change made in the panel
    /// without a restart. A trailing slash is dropped: this value is prefixed to
    /// `/api/...` paths, where a doubled slash is a different URL.
    pub fn base_url(&self) -> String {
        if !self.site.is_empty() {
            return self.site.trim_end_matches('/').to_owned();
        }
        self.db.get("site_url").map(|value| value.trim().trim_end_matches('/').to_owned()).unwrap_or_default()
    }

    /// Whether a session cookie may be marked Secure. With a known address this
    /// follows its scheme; without one the hub does not know the address it was
    /// reached on and must rely on the request, where three headers can say
    /// https: the browser's `Origin`, a TLS-terminating proxy's
    /// `X-Forwarded-Proto`, and Cloudflare's `CF-Visitor`. A hub answering plain
    /// HTTP directly sees none. Marking the cookie Secure over plain HTTP would
    /// cause the browser to discard the session.
    ///
    /// Any one of them suffices. A false https costs only the sender's own
    /// session, while a missed one leaves the cookie in the clear -- and each
    /// header alone misses a common shape: a proxy behind a TLS edge rewrites
    /// `X-Forwarded-Proto` to its own `http` hop, `CF-Visitor` exists only behind
    /// Cloudflare, and `Origin` is absent from the navigation that ends GitHub
    /// sign-in. Only that last case still depends on the proxies; a known
    /// `https://...` address sets the flag regardless.
    pub fn secure_cookies(&self, headers: &HeaderMap) -> bool {
        let site = self.base_url();
        if !site.is_empty() {
            return !site.starts_with("http://");
        }
        request_is_https(headers)
    }

    /// Whether this hub's known address is one OIDC may be offered on.
    ///
    /// `redirect_uri` is a protocol parameter: the authorize request carries it
    /// and the token exchange repeats it verbatim (RFC 6749 §4.1.3). A plaintext
    /// address therefore puts the authorization code on the wire in the clear,
    /// so the flow is not offered at all -- neither as a button nor as a route.
    /// GitHub is unaffected: it never sends a `redirect_uri`, taking the callback
    /// from the OAuth app's own registration, so the address plays no part.
    ///
    /// Empty means the hub does not know its address, which is the same refusal.
    pub fn oidc_address_ok(&self) -> bool {
        self.base_url().starts_with("https://")
    }
}

/// Whether the browser reached the hub over https, from the request alone.
///
/// Three headers can say so and any one suffices, because each alone misses a
/// common shape: a proxy behind a TLS edge rewrites `X-Forwarded-Proto` to its
/// own `http` hop, `CF-Visitor` exists only behind Cloudflare, and `Origin` is
/// absent from the navigation that ends sign-in. See [`App::secure_cookies`],
/// which is the same question asked for a different purpose.
pub fn request_is_https(headers: &HeaderMap) -> bool {
    let header = |name| headers.get(name).and_then(|v| v.to_str().ok());
    header("origin").is_some_and(|o| o.starts_with("https://"))
        || forwarded_proto(headers) == Some("https")
        || header("cf-visitor")
            .and_then(|v| serde_json::from_str::<serde_json::Value>(v).ok())
            .is_some_and(|v| v["scheme"] == "https")
}

/// The scheme the browser used, as reported by a reverse proxy. Chained proxies
/// append to the header, so the browser's own hop is the first value.
fn forwarded_proto(headers: &HeaderMap) -> Option<&str> {
    let chain = headers.get("x-forwarded-proto")?.to_str().ok()?;
    Some(chain.split(',').next()?.trim())
}

/// Where this project publishes its releases. One tag carries every asset the
/// hub reads -- both agent architectures, each beside its signature -- so a
/// single repository name answers for the hub's own lookup and for the relay.
///
/// The *default* source, not the only one: a host can point the hub at a mirror
/// with the installer's `--release-base` or with the panel's own setting. What
/// both keep is the shape -- one directory holding `versions.json` and the
/// assets by name -- since the signature, not the address, is what makes a
/// release trustworthy. See [`release_source`].
pub const REPO: &str = "imlilian/vps-probe";

/// The address a hub fetches releases from when nothing else was said.
pub fn official_release_base() -> String {
    format!("https://github.com/{REPO}/releases/latest/download")
}

/// The base releases are fetched from: the installer's `--release-base` if this
/// hub was started with one, else the panel's `release_source`, else
/// [`official_release_base`].
///
/// The command line wins, as `--site` does and for the same reason: the flag is
/// what the unit file carries across upgrades, it is the more explicit statement
/// of intent, and the panel says so by refusing to edit the setting. A mirror
/// deployment is by definition one whose hub is upgraded by re-running
/// `install-hub.sh`, so the flag is always at hand there.
///
/// Normalised to a bare base -- no trailing slash -- because it is joined with
/// `/…` paths, where a doubled slash is a different URL.
pub fn release_source(app: &App) -> String {
    let fixed = app.release_base.trim().trim_end_matches('/');
    if !fixed.is_empty() {
        return fixed.to_owned();
    }
    let saved = app.db.get("release_source").unwrap_or_default();
    let saved = saved.trim().trim_end_matches('/');
    if saved.is_empty() {
        official_release_base()
    } else {
        saved.to_owned()
    }
}

/// Whether `source` is this project's own release page, the one the panel's
/// GitHub proxy is written for. A mirror states its own address, which a proxy
/// for github.com cannot help with.
pub fn is_official(source: &str) -> bool {
    // Both shapes a person types: the directory, or the versions file inside it.
    // `version_url_for` accepts either, so this must too -- otherwise a source
    // stored with the file's name stops being recognised as the official one, and
    // the GitHub proxy it needs is silently not applied.
    let source = source.trim().trim_end_matches('/');
    let source = source.strip_suffix("/versions.json").unwrap_or(source);
    source.trim_end_matches('/') == official_release_base()
}

/// The `versions.json` the source publishes. Accepted with or without the file
/// name, so a source can be written either as the directory the assets sit in or
/// as the file itself; both are stored as the directory.
///
/// Behind the panel's GitHub proxy only for the official source: a hub that
/// cannot reach github.com cannot relay to any node, so the answer is the same
/// for every install command, and the proxy is what turns that around.
pub fn version_url(app: &App) -> String {
    version_url_for(app, &release_source(app))
}

/// As [`version_url`], for a source the caller already has: the panel's test
/// reads a value that is typed but not saved, which the hub has never stored.
pub fn version_url_for(app: &App, source: &str) -> String {
    version_url_with(&app.db.get("github_proxy").unwrap_or_default(), source)
}

/// As [`version_url_for`], with a proxy the caller holds rather than one in the
/// settings.
pub fn version_url_with(proxy: &str, source: &str) -> String {
    let source = source.trim().trim_end_matches('/');
    let url = if source.ends_with("/versions.json") {
        source.to_owned()
    } else {
        format!("{source}/versions.json")
    };
    if is_official(source) {
        proxied_by(proxy, url)
    } else {
        url
    }
}

/// The directory the release assets live in, from what the source's
/// `versions.json` said: its `download` field when it names one, else the
/// directory the versions file itself came from.
///
/// Two positions are needed because a release's metadata wants a stable address
/// while its assets must never change. GitHub's `latest/download` is both at
/// once; a forge that publishes under `/releases/download/<tag>/` is not, and
/// then `download` is the field that says where this version's files are. Kept
/// free of any template of our own: `versions.json` is per release, so the file
/// itself is where the answer belongs.
pub fn asset_base(version_url: &str, download: &str) -> String {
    let download = download.trim().trim_end_matches('/');
    if !download.is_empty() {
        return download.to_owned();
    }
    version_url.strip_suffix("/versions.json").unwrap_or(version_url).trim_end_matches('/').to_owned()
}

/// The one-line installer pasted onto a new VPS. Served under two paths: the
/// current name, and `/install.sh`, which commands pasted before the rename
/// still carry. Both return the same bytes, so neither is a redirect that a
/// `curl -fsSL` without -L would silently skip.
async fn install_script() -> Response {
    ([(header::CONTENT_TYPE, "text/x-shellscript")], include_str!("../install-agent.sh")).into_response()
}

/// Where one agent binary of the current release is, given the asset directory
/// [`asset_base_now`] resolved.
///
/// The name is fixed by the release job and by `install-agent.sh`, which asks for
/// the same one through `/probe/{arch}`; a mirror has to serve it unchanged. This
/// URL is fetched on an anonymous request, so the source decides that path. It
/// remains within the bounds `agent_binary` already enforces: four concurrent
/// transfers, a response within [`RELAY_HEAD`], a capped body and a signature.
fn release_url(asset_base: &str, arch: &str) -> String {
    format!("{asset_base}/probe-agent-{arch}-unknown-linux-musl")
}

/// Places the panel's GitHub proxy in front of a github.com URL when one is
/// set. Shared by the agent relay and the release lookup: a hub that cannot
/// reach github.com for one cannot reach it for the other.
pub fn proxied(app: &App, url: String) -> String {
    proxied_by(&app.db.get("github_proxy").unwrap_or_default(), url)
}

/// As [`proxied`], with the proxy named rather than read from the settings: the
/// panel's test has to ask through the value it has typed but not yet saved, or the
/// answer describes a configuration nobody is using.
pub fn proxied_by(proxy: &str, url: String) -> String {
    let proxy = proxy.trim().trim_end_matches('/');
    if proxy.is_empty() {
        url
    } else {
        format!("{proxy}/{url}")
    }
}

/// A source's `versions.json`, as the hub reads it.
///
/// `tag` names the release, `hub` and `agent` say which versions of the two
/// components it carries, and `download` says where its assets are -- needed only
/// where the assets do not sit in the directory the file came from. Every field
/// is optional on the wire: a release cut before a field existed, a hand-written
/// mirror, and a source that has only ever published `hub`/`agent` must all
/// install.
#[derive(serde::Deserialize, Default)]
pub struct ReleaseVersions {
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub hub: String,
    #[serde(default)]
    pub agent: String,
    #[serde(default)]
    pub download: String,
}

/// The most a `versions.json` may weigh. It is four short strings; this cap only
/// keeps a redirected proxy page from being parsed as one.
const MAX_VERSIONS_JSON: usize = 4096;

/// How long a successful read answers when the panel asks. A panel left open on a
/// screen costs four lookups a day, well inside what a source tolerates.
pub const RELEASES_FRESH: i64 = 6 * 3600;

/// How long a failed read is remembered, so a single unreachable moment does not
/// hide an update for the rest of the day and a source that is down is not asked
/// again on every page load.
pub const RELEASES_RETRY: i64 = 600;

/// How long the asset directory is reused when a node is relayed an agent.
///
/// Far shorter than the panel's window, and for a reason that does not apply to
/// version numbers: `download` names one release's directory, so a stale answer
/// hands the previous agent to every node that installs -- which presents as "the
/// upgrade did nothing", with nothing in any log to say why. The cost is one small
/// GET, and only when an agent is actually relayed.
pub const RELEASE_ASSET_FRESH: i64 = 300;

/// One GET of the source's `versions.json`, or `None` where it could not be read
/// or parsed. The parse error is kept apart from the fetch error for the panel's
/// test, where "not JSON" is the answer to a source address that serves a page.
pub async fn read_versions_at(app: &App, url: &str) -> Result<ReleaseVersions, String> {
    let body = fetch_asset(app, url, "versions file", MAX_VERSIONS_JSON).await?;
    serde_json::from_slice(&body)
        .map_err(|e| format!("{} 的这个文件不是 versions.json：{e}", source_name(url)))
}

pub async fn read_versions(app: &App) -> Option<ReleaseVersions> {
    read_versions_at(app, &version_url(app)).await.ok()
}

/// The source's answer, refreshed when the one held is older than `max_age`.
///
/// Two callers want different ages -- version numbers may be hours old, an asset
/// directory may not -- over one stored answer, so each passes its own. A failed
/// read replaces the answer with an empty one rather than serving the old one as
/// current; both callers hold it only for their retry window, so the next attempt
/// is soon.
///
/// Where the file does not say which versions it carries, the tag answers for
/// both, which is what this did before the file existed and what a release cut
/// before it did.
pub async fn releases_now(app: &App, max_age: i64) -> Releases {
    let now = crate::clock::stamp();
    // Poisoning is ignored on purpose. The lock holds version numbers kept for
    // display, so a write interrupted by a panic leaves nothing a reader has to
    // trust; refusing to read it would take the panel down with it.
    let source = release_source(app);
    let cached = app.releases.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if fresh_enough(&cached, now, max_age, &source) {
        return cached;
    }
    let read = match read_versions(app).await {
        Some(v) => interpreted(v, now, &source),
        None => Releases { read_at: now, source: source.clone(), ..Default::default() },
    };
    // A read that began before the source changed describes a source this hub no
    // longer uses; storing it would hand the panel the old versions for another six
    // hours, which reads as a save that did nothing.
    let mut held = app.releases.lock().unwrap_or_else(|e| e.into_inner());
    if release_source(app) == source {
        *held = read.clone();
    }
    read
}

/// Whether the answer held still stands for a caller that accepts `max_age`.
///
/// A failed read -- one that carried no versions at all -- stands only for
/// [`RELEASES_RETRY`], so a single unreachable moment does not hide an update for
/// the rest of the day, and never for longer than the caller asked for.
pub fn fresh_enough(cached: &Releases, now: i64, max_age: i64, source: &str) -> bool {
    let holds =
        if cached.hub.is_empty() || cached.agent.is_empty() { RELEASES_RETRY.min(max_age) } else { max_age };
    // A negative age is a clock set back since the read, not a fresh answer, and an
    // answer about another source is not an answer about this one.
    cached.source == source.trim_end_matches('/')
        && cached.read_at != 0
        && (0..holds).contains(&(now - cached.read_at))
}

/// What a parsed `versions.json` amounts to.
///
/// A field the file leaves out falls back to the tag, which is what a release cut
/// before the file existed leaves us: the tag is then the only name the source
/// published, and it is true. `v1.2.0` and `1.2.0` are the same release -- the
/// panel prints its own `v` in front of what it shows -- so the leading one is
/// dropped once, here, rather than by every reader.
pub fn interpreted(v: ReleaseVersions, now: i64, source: &str) -> Releases {
    let tag = v.tag.trim().trim_start_matches('v').trim().to_owned();
    let pick = |field: &str| {
        let field = field.trim();
        if field.is_empty() {
            tag.clone()
        } else {
            field.to_owned()
        }
    };
    Releases {
        read_at: now,
        hub: pick(&v.hub),
        agent: pick(&v.agent),
        tag,
        download: v.download.trim().to_owned(),
        source: source.trim_end_matches('/').to_owned(),
    }
}

/// The directory agent binaries are fetched from right now; see [`asset_base`].
pub async fn asset_base_now(app: &App) -> String {
    let read = releases_now(app, RELEASE_ASSET_FRESH).await;
    let base = asset_base(&version_url(app), &read.download);
    // A `download` naming a github.com address still needs the proxy; one derived
    // from the versions URL already sits behind it.
    if read.download.trim().is_empty() || !is_official(&release_source(app)) {
        base
    } else {
        proxied(app, base)
    }
}

/// The name to blame in a message about a URL: the host it addresses. The path is
/// left out because a source address is sometimes an internal one, and what the
/// reader needs is which machine did not answer.
fn source_name(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_else(|| "the release source".to_owned())
}

/// How many release downloads the hub relays concurrently.
///
/// This route takes no credentials, and one request costs an outbound fetch from
/// GitHub plus 1.8 MB of egress -- the most expensive operation an anonymous
/// caller can request. Each transfer holds the binary whole while it is
/// verified, at most [`MAX_AGENT_BINARY`]; this bounds how many may run, closing
/// the same gap as the password gate in `auth`.
///
/// Four, because a node installs once: the load is a burst, not a sustained
/// workload. A batch install or upgrade sent to many machines at once -- by an
/// SSH client broadcasting one command, a provider's boot script, a parallel
/// tool -- arrives as exactly that burst, so a request past the four waits
/// its turn for up to [`RELAY_WAIT`] rather than being refused at once, which
/// would fail eight of twelve parallel downloads within 2 ms. The semaphore is
/// FIFO, and a waiting request holds its connection alone: no fetch, no buffer.
/// Waiters are not counted, so how many can wait is bounded by the connections
/// the process may hold, the same bound as for a client that connects and then
/// sends nothing.
const RELAY_SLOTS: usize = 4;
static RELAY_GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(RELAY_SLOTS);

/// Longest a request waits for a relay slot before the 503. Below the 60 s nginx
/// and the 100 s Cloudflare allow for a response head, so the refusal is the
/// hub's own and says why; `install-agent.sh` retries it. At about a second per
/// transfer, four slots drain some 120 queued machines within it.
const RELAY_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Longest a request may take to produce its response head, the wait for a
/// slot included: below the 60 s nginx allows. The binary is verified whole
/// before the head is sent, so the download from GitHub falls within it.
const RELAY_HEAD: std::time::Duration = std::time::Duration::from_secs(55);

/// Longest a relay may hold its permit once the response is under way.
///
/// Deliberately generous, since a node on a slow link must still transfer
/// 1.8 MB; what it rules out is a transfer that never completes.
const RELAY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(180);

/// Holds a relay permit until the last byte has been sent. The handler returns
/// once the response head is built, so a permit dropped there would gate only
/// the fetch and leave the transfer -- the expensive part -- unbounded.
///
/// The permit is not held here, because "until the last byte" has no upper bound
/// of its own: a client that stops reading leaves hyper unable to flush, hyper
/// then stops polling this stream, and a deadline checked in `poll_next` would
/// never run -- nor would the upstream timeout on the reqwest body, which is
/// equally poll-driven. Four connections that accept the response and never read
/// it would hold all four slots for as long as they remained open, and
/// `/probe/{arch}` is the path every node installs through. The permit therefore
/// belongs to a task with its own timer, and this end of the channel -- dropped
/// with the body, whether it completed or the connection died -- releases it
/// early.
struct Metered<S> {
    inner: S,
    _done: tokio::sync::oneshot::Sender<()>,
}

/// Wraps `inner` and parks `permit` on a task that releases it when the body is
/// dropped or [`RELAY_DEADLINE`] elapses, whichever comes first.
fn metered<S>(inner: S, permit: tokio::sync::SemaphorePermit<'static>) -> Metered<S> {
    let (_done, body_gone) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        // Either arm ends the task, which drops the permit. `body_gone` resolves
        // as an error the moment the sender is dropped, which is the signal.
        let _permit = permit;
        let _ = tokio::time::timeout(RELAY_DEADLINE, body_gone).await;
    });
    Metered { inner, _done }
}

impl<S: futures_core::Stream + Unpin> futures_core::Stream for Metered<S> {
    type Item = S::Item;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::pin::Pin::new(&mut self.inner).poll_next(cx)
    }
}

/// The key the agent's release job signs each binary with (ed25519, the raw 32
/// bytes). Rotating it takes a hub release.
const AGENT_SIGNING_KEY: [u8; 32] = [
    0x11, 0x68, 0xdd, 0x76, 0xce, 0x3d, 0xab, 0xde, 0xf2, 0xbf, 0x7f, 0xf3, 0x58, 0xb4, 0x0b, 0x31, 0xee,
    0xbf, 0x03, 0xb3, 0xef, 0x2b, 0xef, 0xde, 0xe0, 0xd6, 0x6a, 0xf1, 0xe5, 0xce, 0xfa, 0x8f,
];

/// Far above the 1.8 MB an agent weighs; bounds what a proxy can make the hub
/// hold, four at a time under [`RELAY_GATE`].
const MAX_AGENT_BINARY: usize = 16 << 20;

/// Whether `signature` is `key`'s over `binary`.
fn signed(key: &[u8], binary: &[u8], signature: &[u8]) -> bool {
    use ring::signature::{UnparsedPublicKey, ED25519};
    UnparsedPublicKey::new(&ED25519, key).verify(binary, signature).is_ok()
}

/// Whether `binary` is an ELF executable for `arch`. A signature covers the
/// bytes alone, so a mirror could answer one architecture's request with the
/// other's signed binary, and `install-agent.sh` would replace a running agent with
/// one that cannot start.
fn built_for(binary: &[u8], arch: &str) -> bool {
    let machine: u16 = if arch == "aarch64" { 183 } else { 62 };
    binary.get(18..20).is_some_and(|m| u16::from_le_bytes([m[0], m[1]]) == machine)
}

/// Whether the hub may hand `binary` to `install-agent.sh` on an `arch` machine.
fn relayable(key: &[u8], binary: &[u8], signature: &[u8], arch: &str) -> bool {
    signed(key, binary, signature) && built_for(binary, arch)
}

/// One GET of a release asset, whole, refused past `max` bytes. Public for the
/// panel's version lookup, which reads `versions.json` through the same
/// channel -- proxy included -- as the agent binary it describes.
///
/// What failed is named by host, never by URL: a source address is sometimes an
/// internal one, and nothing a reader can act on lives in its path. The whole URL
/// and the error behind it go to the log, which is not reachable from outside.
pub async fn fetch_asset(app: &App, url: &str, what: &str, max: usize) -> Result<Vec<u8>, String> {
    // Named by what failed, never by where: this text is returned to whoever asked,
    // and on the agent relay that is an anonymous caller. A host name and a status
    // code out of a document the source controls is what a look around an internal
    // network looks like. The URL and the error behind it go to the log, which is
    // not reachable from outside.
    let mut res = app.http.get(url).timeout(RELAY_HEAD).send().await.map_err(|e| {
        warn!("fetching {url} failed: {e:#}");
        "the hub could not reach the release source; its log has the details".to_owned()
    })?;
    if !res.status().is_success() {
        return Err(format!("the release source answered {} for the {what}", res.status()));
    }
    let too_large = || format!("the release source sent more than {max} bytes for the {what}");
    let declared = res.content_length().unwrap_or(0);
    if declared > max as u64 {
        return Err(too_large());
    }
    let mut body = Vec::with_capacity(declared as usize);
    loop {
        match res.chunk().await {
            Ok(Some(chunk)) if body.len() + chunk.len() <= max => body.extend_from_slice(&chunk),
            Ok(Some(_)) => return Err(too_large()),
            Ok(None) => return Ok(body),
            Err(e) => {
                warn!("reading {url} failed: {e:#}");
                return Err(format!("the release source cut off the {what}; try again"));
            }
        }
    }
}

/// The verified binary as a one-item body, so [`metered`] holds the permit
/// until it has been sent.
struct Once(Option<axum::body::Bytes>);

impl futures_core::Stream for Once {
    type Item = Result<axum::body::Bytes, std::convert::Infallible>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::task::Poll::Ready(self.0.take().map(Ok))
    }
}

/// Serves the agent binary from the hub itself, so a node that can reach the hub
/// can install without reaching GitHub: IPv6-only machines cannot resolve
/// github.com, and neither can blocked networks.
///
/// `install-agent.sh` executes these bytes as root on every node, and through the
/// panel's `github_proxy` they come from a mirror the operator does not run. So
/// the binary is held whole and relayed only under the release job's signature,
/// fetched from the same place: a mirror can withhold or replace either, but
/// cannot produce a signature that verifies. The key is the hub's, not the
/// release's, so an agent release needs no hub release.
async fn agent_binary(State(app): State<Shared>, Path(arch): Path<String>) -> Response {
    if !matches!(arch.as_str(), "x86_64" | "aarch64") {
        return api::answer(StatusCode::NOT_FOUND, "unknown architecture");
    }
    let asked = tokio::time::Instant::now();
    let Ok(Ok(permit)) = tokio::time::timeout(RELAY_WAIT, RELAY_GATE.acquire()).await else {
        return api::answer(StatusCode::SERVICE_UNAVAILABLE, "too many downloads in flight, try again");
    };
    // Reading the asset directory costs one request before the binary itself, and
    // only where the source publishes under a per-release path. It sits inside the
    // deadline, so a source too slow to answer that is refused the same way as one
    // too slow to answer for the binary.
    //
    // English, as `install-agent.sh` prints it after its own English line.
    let fetched = async {
        let url = release_url(&asset_base_now(&app).await, &arch);
        let sig = format!("{url}.sig");
        let (binary, signature) = tokio::try_join!(
            fetch_asset(&app, &url, "agent binary", MAX_AGENT_BINARY),
            fetch_asset(&app, &sig, "agent signature", 64),
        )?;
        if !relayable(&AGENT_SIGNING_KEY, &binary, &signature, &arch) {
            warn!("{url} does not match its signature or architecture; not relayed");
            return Err(
                "the agent binary failed its signature check, so the hub refused to relay it".to_owned()
            );
        }
        Ok(binary)
    };
    let budget = RELAY_HEAD.saturating_sub(asked.elapsed());
    let Ok(fetched) = tokio::time::timeout(budget, fetched).await else {
        warn!("relaying an agent for {arch} took longer than {} s", RELAY_HEAD.as_secs());
        return api::answer(
            StatusCode::BAD_GATEWAY,
            "the release source was too slow to deliver the agent before the response deadline",
        );
    };
    match fetched {
        Ok(binary) => (
            [(header::CONTENT_TYPE, "application/octet-stream")],
            axum::body::Body::from_stream(metered(Once(Some(binary.into())), permit)),
        )
            .into_response(),
        Err(refusal) => api::answer(StatusCode::BAD_GATEWAY, refusal),
    }
}

// ---- startup ----

struct Args {
    listen: SocketAddr,
    /// True when `--listen` was omitted, the only case where a refused v6
    /// wildcard may fall back to v4 silently: an explicitly named address is
    /// taken literally.
    listen_defaulted: bool,
    database: String,
    site: String,
    /// Empty when the release source was not named on the command line, which
    /// leaves the panel's setting in charge; see [`release_source`].
    release_base: String,
    reset_password: bool,
}

/// The default listen address. A v6 wildcard also accepts IPv4 through
/// v4-mapped addresses, so one socket serves both -- but only where the kernel
/// permits it: `bindv6only=1` makes it v6-only and drops every IPv4 node, and a
/// kernel booted with `ipv6.disable=1` has no `/proc/sys/net/ipv6` and cannot
/// bind the address at all.
///
/// The proc read is justified because the failure is silent at both ends: a
/// v6-only node has no route to an IPv4 address, so it simply never connects.
fn default_listen() -> &'static str {
    match std::fs::read_to_string("/proc/sys/net/ipv6/bindv6only") {
        Ok(flag) if flag.trim() == "0" => "[::]:28080",
        _ => "0.0.0.0:28080",
    }
}

fn parse_args() -> Result<Args> {
    let mut listen = None;
    let mut database = "probe.db".to_owned();
    let mut site = String::new();
    let mut release_base = String::new();
    let mut reset_password = false;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = || it.next().unwrap_or_default();
        match arg.as_str() {
            "--listen" => listen = Some(value()),
            "--db" => database = value(),
            "--site" => site = value(),
            "--release-base" => release_base = value(),
            "--reset-password" => reset_password = true,
            "-V" | "--version" => {
                println!("probe-hub {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "-h" | "--help" => {
                println!(
                    "probe-hub {}\n\n\
                     Usage: probe-hub [--listen [::]:28080] [--db probe.db] [--site https://hub.example.com]\n       \
                     probe-hub [--release-base https://dl.example.com/vps-probe]\n       \
                     probe-hub --db probe.db --reset-password\n\n\
                     --listen defaults to [::]:28080, one socket serving IPv6 and IPv4\n\
                     both; where the kernel has no dual-stack sockets it is 0.0.0.0:28080.\n\
                     --site is the https:// domain agents should use. Left out, the hub\n\
                     answers on whatever ip:port it is asked, and the panel builds install\n\
                     commands from the address in the browser's bar, which behind a TLS\n\
                     reverse proxy is already right. It is needed where agents reach the\n\
                     hub by another name than the panel's; where the panel is opened\n\
                     through an SSH tunnel, whose loopback address no node can reach and\n\
                     which adds no node without it; and where GitHub sign-in sits behind\n\
                     proxies that do not report https -- no X-Forwarded-Proto, or a CDN\n\
                     other than Cloudflare ahead of an nginx that rewrites it to http --\n\
                     since it then sets the session cookie's Secure flag. A value that is\n\
                     not an https:// domain disables adding nodes.\n\
                     --release-base is the directory releases are fetched from, when it is\n\
                     not this project's own GitHub page: a mirror, a company-internal copy,\n\
                     a forge of another shape. It must serve the same file names under\n\
                     <url>/, or name its own directory in the versions.json field\n\
                     `download`, and the binaries are still checked against the compiled-in\n\
                     key, so an http:// mirror is as safe as an https:// one -- less\n\
                     private, no less verified. Given here it is what the panel uses and\n\
                     the panel cannot change it; the installer writes it when it was told\n\
                     the same thing.\n\
                     --reset-password replaces the emergency password, signs every session\n\
                     out, prints the new password and exits. The database must exist.",
                    env!("CARGO_PKG_VERSION")
                );
                std::process::exit(0);
            }
            other => anyhow::bail!("unknown argument: {other}"),
        }
    }
    let listen_defaulted = listen.is_none();
    let listen: SocketAddr = listen.unwrap_or_else(|| default_listen().to_owned()).parse()?;
    Ok(Args {
        listen,
        listen_defaulted,
        database,
        site: site.trim_end_matches('/').to_owned(),
        // Only the scheme is checked here: a hub that refuses to start over the
        // shape of an address is worse than one that answers 502 and says which
        // host it could not reach. The panel's write path holds the same rule.
        release_base: {
            let base = release_base.trim().trim_end_matches('/').to_owned();
            if !base.is_empty() && !(base.starts_with("https://") || base.starts_with("http://")) {
                anyhow::bail!("--release-base must start with https:// or http://: {base}");
            }
            base
        },
        reset_password,
    })
}

/// The soft open-file limit the hub asks for. Every agent holds one descriptor,
/// every open page another, and every request in flight a third. 65536 leaves
/// about 65 for each of the 1000 nodes a hub is sized for.
const NOFILE_TARGET: u64 = 65_536;

/// Raises the soft open-file limit toward [`NOFILE_TARGET`], capped by the hard
/// one. systemd and Docker start a process at a soft limit of 1024, which Rust
/// does not raise as Go does: with about a thousand connections `accept` fails
/// with EMFILE, which the server retries silently, and the hub stops answering
/// without logging a line (measured: 846 of 1000 agents connected, `/api/me`
/// unanswered).
fn raise_open_files() {
    use rustix::process::{getrlimit, setrlimit, Resource};
    let mut limit = getrlimit(Resource::Nofile);
    // Unlimited needs nothing.
    let Some(soft) = limit.current else { return };
    let wanted = limit.maximum.map_or(NOFILE_TARGET, |hard| hard.min(NOFILE_TARGET));
    let mut now = soft;
    if soft < wanted {
        limit.current = Some(wanted);
        match setrlimit(Resource::Nofile, limit) {
            Ok(()) => now = wanted,
            Err(e) => warn!("open-file limit could not be raised from {soft}: {e}"),
        }
    }
    if now < NOFILE_TARGET {
        warn!(
            "open-file limit is {now}, and the hub stops accepting connections near it. Raise \
             LimitNOFILE for the service, or --ulimit nofile for the container"
        );
    } else if now > soft {
        info!("open-file limit raised from {soft} to {now}");
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_env("MONITOR_LOG").unwrap_or_else(|_| {
            // `probe_hub`, the crate's own name, not the binary's file name.
            // EnvFilter is authoritative for targets no directive names, so a
            // stale spelling here drops every line the hub writes about
            // itself -- sign-in rejections, the open-file limit, the
            // plain-HTTP warning -- and leaves only tower's. Nothing said so:
            // the process starts, serves, and looks healthy.
            "probe_hub=info,tower_http=warn".into()
        }))
        .init();

    let args = parse_args()?;
    // Delivered on the terminal rather than through the service log, which some
    // hosts do not keep. A running hub reads the hash and its sessions from the
    // database on every request, so the change applies without a restart.
    if args.reset_password {
        // A mistyped path would otherwise create an empty database and print a
        // password no running hub reads.
        anyhow::ensure!(std::path::Path::new(&args.database).is_file(), "no database at {}", args.database);
        // install-hub.sh extracts the password by this exact line prefix.
        println!("Emergency password: {}", new_password(&Db::open(&args.database)?)?);
        return Ok(());
    }
    // After the two arguments that print and exit, so their output stays theirs.
    raise_open_files();
    if let Err(e) = db::temp_files_beside(&args.database) {
        warn!("SQLite keeps its temporary files in its default directory: {e:#}");
    }
    let (notes, inbox) = tokio::sync::mpsc::channel(notify::QUEUE);
    let app =
        Arc::new(App::new(Db::open(&args.database)?, args.site.clone(), args.release_base.clone(), notes));
    let url = advertised_url(&args.site, args.listen);
    first_run(&app, &url)?;
    let port = args.listen.port();
    // On a container's bridge network the host side of `-p` decides who can
    // connect, which the hub cannot see, and a loopback listener would leave the
    // published port with nothing behind it. Under host networking the listener
    // is the host's own, as on a bare host. The marker files do not tell the two
    // apart, so the advice names both.
    let close = if in_container() {
        format!(
            "publish it on the host's loopback only (-p 127.0.0.1:HOST_PORT:{port}) or not at all when \
             the proxy shares the container's network; under host networking, --listen \
             127.0.0.1:{port} instead"
        )
    } else {
        format!("--listen 127.0.0.1:{port}")
    };
    if exposed_over_plain_http(&url) {
        warn!(
            "this hub answers plain HTTP at {url}; sessions and agent tokens travel in the clear. \
             Put it behind a TLS reverse proxy -- the panel builds install commands from the \
             browser's own address, so nothing here has to change -- and close this port so the \
             proxy is the only way in: {close}"
        );
    }
    // The warning above derives from --site, the address the operator
    // advertises. This one derives from the socket actually open, and the two
    // diverge in the deployment that needs it most: `--site https://...` with
    // --listen left at its wildcard default prints nothing while the port answers
    // plain HTTP to anyone who finds it.
    else if !args.listen.ip().is_loopback() {
        warn!(
            "listening on {} in the clear. If a TLS proxy fronts this hub, callers can still reach \
             this port directly, without TLS. Close it so the proxy is the only way in: {close}",
            args.listen
        );
    }
    // Checked once here, because the answer is static: `provisioning_allowed`
    // measures every request against --site, so a value that is not an https
    // domain permanently refuses adding and installing nodes however the panel is
    // reached. The panel names --site in that refusal, and this warning reaches
    // an operator who never opens the panel. A warning rather than a fatal
    // error: the hub still serves everything else, and an operator upgrading
    // into this check should not lose a running hub. `install-hub.sh` refuses
    // the same values where they are entered.
    if !args.site.is_empty() && api::https_domain(&args.site).is_none() {
        warn!(
            "--site {} is not an https domain entry, so adding and installing nodes will be refused \
             however the panel is reached: it has to be https://, a domain rather than an address, \
             and nothing after the host",
            args.site
        );
    }

    let held = app.clone();
    tokio::spawn(housekeeping(app.clone()));
    tokio::spawn(notify::deliver(app.clone(), inbox));
    tokio::spawn(notify::watch(app.clone()));

    let router = router(app.clone());

    let listener = match tokio::net::TcpListener::bind(args.listen).await {
        Ok(listener) => listener,
        // A host that refuses the dual-stack wildcard must still start, and on
        // such a host IPv4 is all there is to serve.
        Err(e) if args.listen_defaulted && args.listen.is_ipv6() => {
            let v4 = SocketAddr::from(([0, 0, 0, 0], args.listen.port()));
            warn!("could not bind {} ({e}); falling back to {v4}", args.listen);
            tokio::net::TcpListener::bind(v4).await?
        }
        Err(e) => return Err(e.into()),
    };
    info!("listening on {} ({url})", listener.local_addr()?);
    serve(listener, router).await;
    // The readings held back from the traffic rows. Unbooked, they cost nothing
    // to a node that reports again under the same boot, but a node rebooting
    // while the hub is down would take them with it.
    agent_ws::book_held(&held, None);
    Ok(())
}

/// Every route the hub serves, in one value.
///
/// Apart, because the wiring is the part that cannot be checked by reading it:
/// a route that is mounted under the wrong layer, or a second path to the same
/// handler that a later edit drops, only shows up in a request. The tests drive
/// this value with `tower` directly; `serve` below adds the accept loop and
/// nothing else.
fn router(app: Shared) -> Router {
    Router::new()
        // Read paths; the public page reaches these unauthenticated.
        .route("/api/me", get(api::me))
        .route("/api/nodes", get(api::nodes))
        .route("/api/nodes/{id}/metrics", get(api::metrics))
        .route("/api/ws", get(api::live_ws))
        // The hub's own liveness, for a checker outside it: the one thing a hub
        // that watches every node cannot watch is itself. Anonymous by design --
        // an uptime monitor holds no session -- and named under `/api/` so the
        // panel's namespace stays the only one a proxy has to pass through.
        .route("/api/health", get(api::health))
        // Sign-in.
        .route("/api/auth/login", post(auth::login))
        .route("/api/auth/logout", post(auth::logout))
        .route("/api/auth/github", get(auth::github_start))
        .route("/api/auth/github/callback", get(auth::github_callback))
        .route("/api/auth/oidc", get(auth::oidc_start))
        .route("/api/auth/oidc/callback", get(auth::oidc_callback))
        // Panel.
        .route("/api/nodes", post(api::create_node))
        .route("/api/register-window", post(api::open_register).delete(api::close_register))
        .route("/api/nodes/order", put(api::reorder_nodes))
        .route("/api/nodes/batch", put(api::update_nodes))
        .route("/api/nodes/{id}", put(api::update_node).delete(api::delete_node))
        .route("/api/nodes/{id}/token", get(api::node_token).post(api::reset_token))
        .route("/api/nodes/{id}/traffic", put(api::patch_traffic))
        .route("/api/nodes/{id}/ping-tasks", put(api::set_node_ping_tasks))
        .route("/api/ping-tasks", get(api::ping_tasks).post(api::save_ping_task))
        .route("/api/ping-tasks/order", put(api::reorder_ping_tasks))
        .route("/api/ping-tasks/{id}", delete(api::delete_ping_task))
        .route("/api/sessions", get(api::sessions))
        .route("/api/sessions/{id}", delete(api::delete_session))
        .route("/api/settings", get(api::settings).put(api::save_settings))
        .route("/api/version", get(api::versions))
        .route("/api/release/source", post(api::release_source))
        .route("/api/notify/test", post(notify::test))
        .route("/api/rates", get(rates::public))
        .route("/api/notify/presets", get(notify::presets))
        .route("/api/db", get(api::db_stats))
        .route("/api/db/backup", get(api::db_backup))
        .route("/api/db/vacuum", post(api::db_vacuum))
        .fallback(frontend::serve)
        // Every body above is a JSON form of a few KiB at most.
        .layer(tower_http::limit::RequestBodyLimitLayer::new(64 * 1024))
        // The chunked upload, merged after that layer rather than beneath it. It
        // raises the ceiling on a single request to `api::MAX_CHUNK`, not on the
        // file behind it: a 1 GiB backup arrives as 256 of the panel's 4 MiB
        // pieces, so no reverse proxy needs to know the database size. The
        // whole-file ceiling lives on `total` and is checked on the first request.
        .merge(
            Router::new()
                .route("/api/db/restore", post(api::db_restore))
                .layer(tower_http::limit::RequestBodyLimitLayer::new(api::MAX_CHUNK))
                .with_state(app.clone()),
        )
        .layer(axum::middleware::from_fn(api::same_origin_writes))
        .layer(axum::middleware::map_response(api::plain_errors))
        // Agents, merged after those layers: `install-agent.sh` and the agent print these
        // replies beside their own English output, so they are left as written.
        .merge(
            Router::new()
                .route("/api/agent/ws", get(agent_ws::handler))
                .route("/api/agent/echo", get(agent_ws::echo))
                .route("/api/agent/register", post(api::agent_register))
                .route("/install-agent.sh", get(install_script))
                .route("/install.sh", get(install_script))
                .route("/probe/{arch}", get(agent_binary))
                .layer(tower_http::limit::RequestBodyLimitLayer::new(64 * 1024))
                .with_state(app.clone()),
        )
        .layer(tower_http::compression::CompressionLayer::new().compress_when(compressible()))
        .with_state(app)
}

/// Serves HTTP/1 until a stop signal, then lets in-flight requests finish.
///
/// `axum::serve` gives hyper no timer, and without one hyper enforces no
/// header read timeout: a connection that sends nothing, half a request head,
/// or idles between keep-alive requests would hold its descriptor indefinitely,
/// and 1100 such connections would stop a hub limited to 1024 descriptors. With
/// the timer every wait for a request head ends after hyper's default 30 s. A
/// WebSocket has left hyper once upgraded and is bounded by its own heartbeat.
async fn serve(listener: tokio::net::TcpListener, router: Router) {
    use axum::extract::ConnectInfo;
    use hyper::body::Incoming;
    use hyper_util::rt::{TokioIo, TokioTimer};
    use hyper_util::service::TowerToHyperService;
    use tower::ServiceExt;

    let mut http1 = hyper::server::conn::http1::Builder::new();
    http1.timer(TokioTimer::new());
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(());
    let mut stop = std::pin::pin!(shutdown());
    loop {
        let (stream, peer) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(e) => {
                    accept_failed(e).await;
                    continue;
                }
            },
            () = &mut stop => break,
        };
        // hyper has no write timeout, so a client that stops reading would park
        // its response on a closed window and hold the descriptor indefinitely.
        // The kernel aborts a window that stays closed, or data that nobody
        // acknowledges, after this long.
        let _ = rustix::net::sockopt::set_tcp_user_timeout(&stream, STALL.as_millis() as u32);
        let service = router.clone().map_request(move |mut req: axum::http::Request<Incoming>| {
            req.extensions_mut().insert(ConnectInfo(peer));
            req
        });
        let conn = http1.serve_connection(TokioIo::new(stream), TowerToHyperService::new(service));
        let mut stop_rx = stop_rx.clone();
        tokio::spawn(async move {
            let mut conn = std::pin::pin!(conn.with_upgrades());
            tokio::select! {
                _ = conn.as_mut() => return,
                _ = stop_rx.changed() => conn.as_mut().graceful_shutdown(),
            }
            let _ = conn.await;
        });
    }
    drop((listener, stop_rx));
    let _ = stop_tx.send(());
    // Every connection task holds a receiver until its connection ends. A
    // client that stops reading, or sits on half a request head, would hold the
    // drain open past `docker stop`'s 10 s, and the readings booked after it
    // would go with the killed process.
    let _ = tokio::time::timeout(DRAIN, stop_tx.closed()).await;
}

/// How long the peer's receive window may stay shut, or data go unacknowledged,
/// before the kernel drops the connection. The push stream gives up on a send
/// after 10 s of its own; this bounds the rest.
const STALL: std::time::Duration = std::time::Duration::from_secs(60);

/// How long a stop waits for in-flight requests.
const DRAIN: std::time::Duration = std::time::Duration::from_secs(5);

/// An accept that failed for want of a descriptor would fail again at once,
/// so the loop pauses rather than spin while connections close.
async fn accept_failed(e: std::io::Error) {
    use std::io::ErrorKind::{ConnectionAborted, ConnectionRefused, ConnectionReset};
    if !matches!(e.kind(), ConnectionAborted | ConnectionRefused | ConnectionReset) {
        warn!("accept failed: {e}");
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}

/// Waits for whichever stop signal arrives first. SIGTERM is the significant
/// one: it is how systemd stops a service, and without handling it a deploy
/// terminates the hub outright rather than letting it finish in-flight
/// requests.
async fn shutdown() {
    // SIGTERM can always be registered; a failure here indicates a broken
    // runtime, and falling back to Ctrl-C alone would reinstate the problem
    // described above.
    let mut term = signal(SignalKind::terminate()).expect("listen for SIGTERM");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
    info!("shutting down");
    db::halt();
}

/// The address printed at startup: `--site` when given, otherwise the listen
/// address with any wildcard resolved to a concrete one, since
/// `http://0.0.0.0:28080` cannot be opened in a browser.
fn advertised_url(site: &str, listen: SocketAddr) -> String {
    if !site.is_empty() {
        return site.to_owned();
    }
    let ip =
        if listen.ip().is_unspecified() { outbound_ip().unwrap_or_else(|| listen.ip()) } else { listen.ip() };
    format!("http://{}", SocketAddr::new(ip, listen.port()))
}

/// This host's own address on its outbound route. Asking the kernel to route a
/// datagram it never sends is the cheapest way to select one interface among
/// several, and it answers without any network traffic. Behind NAT it yields the
/// private address, since the hub cannot know its public one; `--site` states it.
fn outbound_ip() -> Option<IpAddr> {
    [("0.0.0.0:0", "1.1.1.1:80"), ("[::]:0", "[2606:4700:4700::1111]:80")].into_iter().find_map(
        |(bind, route_to)| {
            let socket = std::net::UdpSocket::bind(bind).ok()?;
            socket.connect(route_to).ok()?;
            socket.local_addr().ok().map(|addr| addr.ip())
        },
    )
}

/// True when the hub's own address transmits cookies and tokens in the clear.
/// Plain HTTP to loopback is local development; to anything else it means the
/// session cookie is readable by every intermediate hop.
///
/// A hub behind a TLS-terminating proxy or tunnel is excluded by either route:
/// `--site` is then the https:// address even though the listener speaks plain
/// HTTP, and without one the listener is on loopback, unreachable by others.
fn exposed_over_plain_http(site: &str) -> bool {
    let Some(rest) = site.strip_prefix("http://") else {
        return false;
    };
    !host_is_loopback(rest)
}

/// Loopback test over an `authority` such as `example.com:8080` or `[::1]:8080`.
/// IPv6 literals are bracketed, so the port is not split off at the first
/// colon.
fn host_is_loopback(authority: &str) -> bool {
    let authority = authority.split('/').next().unwrap_or("");
    // RFC 3986 places userinfo before the host, so `127.0.0.1:28080@example.com`
    // reads as loopback to any check splitting at the first colon while the
    // browser resolves the name that follows -- and this decides whether the
    // plaintext warning is printed at all. `provisioning_allowed` parses --site
    // with reqwest::Url and strips it there; both must agree.
    let authority = authority.rsplit('@').next().unwrap_or("");
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => authority.split(':').next().unwrap_or(""),
    };
    // Parsed rather than prefix-matched: `127.example.com` is a registered name
    // resolving wherever its owner points it, and reading it as loopback would
    // suppress the only warning that the cookie travels in the clear.
    host.is_empty() || host == "localhost" || host.parse::<IpAddr>().is_ok_and(|a| a.is_loopback())
}

/// Whether the hub runs in a Docker or Podman container, which mark each one
/// with /.dockerenv and /run/.containerenv. The wider signals
/// (/run/systemd/container, cgroup paths) are not consulted: they also mark
/// LXC, and a VPS that is itself an LXC container is a bare host for this
/// purpose.
///
/// ponytail: Kubernetes pods carry neither marker and receive the bare-host
/// advice; checking $KUBERNETES_SERVICE_HOST would cover them.
fn in_container() -> bool {
    ["/.dockerenv", "/run/.containerenv"].into_iter().any(|p| std::path::Path::new(p).exists())
}

/// Prints a one-time admin password when the database is first created, since a
/// fresh hub is otherwise inaccessible until GitHub is configured.
fn first_run(app: &App, url: &str) -> Result<()> {
    if app.db.get("admin_password_hash").is_some() {
        return Ok(());
    }
    let password = new_password(&app.db)?;
    println!(
        "\n  Monitor hub is ready.\n\n  \
         Sign in at {url}/admin\n  \
         Emergency password: {password}\n\n  \
         This is shown once. Change it, and set up GitHub sign-in, under Security.\n"
    );
    Ok(())
}

/// Sets a random 24-character admin password and signs every session out.
///
/// Marked as generated, which is what lets the panel replace it without asking
/// for it: this one is printed once to a terminal or a service log, and a change
/// that demanded it would strand the operator who never read it. The first
/// password set from the panel clears the mark, and everything after that asks
/// for the current one.
fn new_password(db: &Db) -> Result<String> {
    let password = auth::random_token()[..24].to_owned();
    db.replace_password(&auth::hash_password(&password)?)?;
    db.set("password_generated", "on")?;
    Ok(password)
}

/// Cycles stored under a name. Any other length is stored as `<n>m`; the names
/// remain because the public page's own code recognizes only these.
const NAMED_CYCLES: [(&str, u32); 6] = [
    ("monthly", 1),
    ("quarterly", 3),
    ("semiannual", 6),
    ("yearly", 12),
    ("biennial", 24),
    ("triennial", 36),
];

/// The longest cycle accepted, in months: 100 years.
const MAX_CYCLE: u32 = 1_200;

/// Billing cycles as whole months. `once` has none, so it never rolls over.
fn cycle_months(cycle: &str) -> Option<u32> {
    match NAMED_CYCLES.iter().find(|(name, _)| *name == cycle) {
        Some(&(_, months)) => Some(months),
        None => cycle.strip_suffix('m')?.parse().ok().filter(|m| (1..=MAX_CYCLE).contains(m)),
    }
}

/// The stored spelling of a cycle of `months`: its name where it has one.
fn cycle_name(months: u32) -> String {
    NAMED_CYCLES
        .iter()
        .find(|(_, m)| *m == months)
        .map_or_else(|| format!("{months}m"), |(name, _)| (*name).into())
}

/// A node still reporting past its expiry date has been renewed, so the date is
/// rolled forward by whole cycles until it lies in the future.
fn renewed(expires: Date, cycle: &str, today: Date) -> Option<Date> {
    let months = Span::new().months(i64::from(cycle_months(cycle)?));
    let mut next = expires;
    while next < today {
        next = next.checked_add(months).ok()?;
    }
    (next != expires).then_some(next)
}

fn renew_online_nodes(app: &App) -> Result<()> {
    // The hub's local timezone, as with the traffic boundaries: an expiry date
    // is one a person entered, and on a UTC+8 hub `Utc` reports the previous day
    // until 08:00 while the panel already shows it expired.
    let today = crate::clock::today();
    let online: Vec<i64> = app.agents.read().unwrap_or_else(|e| e.into_inner()).keys().copied().collect();
    let nodes = app.db.nodes()?;
    let mut rolled = Vec::new();
    for node in &nodes {
        if !online.contains(&node.id) {
            continue;
        }
        let Some(expires) = node.expires_at.as_deref().and_then(|d| d.parse::<Date>().ok()) else {
            continue;
        };
        let Some(next) = renewed(expires, &node.billing_cycle, today) else { continue };
        app.db.set_expiry(node.id, &next.to_string())?;
        info!("node {} is still up past {expires}, expiry rolled to {next}", node.name);
        rolled.push((node.name.as_str(), format!("{expires} → {next}")));
    }
    notify::renewed(app, rolled);
    Ok(())
}

/// Rolls over expiry dates, expires sessions, sends the daily expiry digest and
/// folds and trims history: once at startup, then on the hour of the hub's clock.
///
/// On the hour because renewal falls due when the hub's date changes. Passes
/// counted from startup would leave an online node shown expired for up to an
/// hour after midnight; aligned, the midnight pass rolls it forward within
/// seconds. A node that comes back online past its expiry date waits for the
/// next hour.
async fn housekeeping(app: Shared) {
    loop {
        // First, so the midnight pass does not wait on anything below.
        if let Err(e) = renew_online_nodes(&app) {
            warn!("rolling expiry dates failed: {e:#}");
        }
        if let Err(e) = app.db.expire_sessions() {
            warn!("expiring sessions failed: {e:#}");
        }
        // Once a day, off the panel's path: a page keeps working without it, and
        // the table it replaces is a day old at most.
        if let Err(e) = rates::refresh_if_due(&app).await {
            warn!("exchange rates: {e:#}");
        }
        // After the roll-over, so the digest lists dates as they now stand.
        match notify::expiry_digest(&app, crate::clock::now()) {
            Ok(Some(note)) => notify::send(&app, note),
            Ok(None) => {}
            Err(e) => warn!("expiry digest failed: {e:#}"),
        }
        // Last, and off the runtime: the first pass after an upgrade folds every
        // hour still held in minute rows and prunes the week's excess, which
        // takes seconds to minutes. Folding precedes pruning, and pruning runs
        // even when folding fails: it keeps minute rows until their hour is
        // folded, and skipping it would leave the database growing.
        let history = app.clone();
        let done = tokio::task::spawn_blocking(move || {
            let keep = history.db.retention_days();
            match history.db.roll_up(crate::clock::stamp(), keep) {
                // More than the hour a pass normally folds is a catch-up, logged
                // for the disk activity it causes.
                Ok(folded) if folded > 1 => info!("folded {folded} hours of history into the hourly tier"),
                Ok(_) => {}
                Err(e) => warn!("folding history failed: {e:#}"),
            }
            history.db.prune(keep)
        })
        .await;
        if let Err(e) = done.map_err(anyhow::Error::from).and_then(|r| r) {
            warn!("maintaining history failed: {e:#}");
        }
        tokio::time::sleep(until_next_hour(crate::clock::now())).await;
    }
}

/// Time from `now` to the start of the next hour on its clock. Read afresh on
/// every pass, so a clock step or a daylight-saving change shifts no later one.
fn until_next_hour(now: ZonedDateTime) -> std::time::Duration {
    // The clock's own minute and second, not UTC's: in a half-hour zone the two
    // disagree by half an hour twice a day. Widened out of `i8`, where 3600 less
    // even the largest minute does not fit.
    let (minute, second) = (i32::from(now.minute()), i32::from(now.second()));
    std::time::Duration::from_secs((3_600 - minute * 60 - second).max(0) as u64)
}

/// Which answers the hub compresses. Not the agent binary, already compressed,
/// nor database backups, hundreds of megabytes on a large fleet: deflating either
/// would occupy the cores argon2 and the SQLite writer share for the whole
/// transfer. Nor an answer marked `no-transform`, which Cloudflare leaves
/// uncompressed as well: the admin node list, whose secrets sit beside strings an
/// agent reports, so that the length of a compressed copy would let one rogue
/// agent guess them a character at a time. nginx's gzip ignores the directive,
/// so a proxy configured to compress JSON compresses this answer regardless.
fn compressible() -> impl Predicate {
    tower_http::compression::predicate::DefaultPredicate::new()
        .and(tower_http::compression::predicate::NotForContentType::const_new("application/octet-stream"))
        .and(|status: StatusCode, _: Version, headers: &HeaderMap, _: &Extensions| {
            // Directives are case-insensitive and comma-separated.
            let no_transform = headers
                .get_all(header::CACHE_CONTROL)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .flat_map(|v| v.split(','))
                .any(|d| d.trim().eq_ignore_ascii_case("no-transform"));
            status != StatusCode::SWITCHING_PROTOCOLS && !no_transform
        })
}

/// A fresh directory under the temp directory, removed with everything in it
/// when dropped, so a failing test leaves nothing behind either. A mutation run
/// fails thousands of them.
#[cfg(test)]
pub(crate) struct TempDir(pub std::path::PathBuf);

#[cfg(test)]
impl TempDir {
    pub fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("monitor-{name}-{:016x}", rand::random::<u64>()));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

#[cfg(test)]
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::http::{StatusCode, Uri};

    #[test]
    fn only_a_binary_signed_with_the_key_is_relayed() {
        use ring::signature::{Ed25519KeyPair, KeyPair};
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let key = pair.public_key().as_ref();
        let binary = b"\x7fELF agent".to_vec();
        let signature = pair.sign(&binary);
        assert!(signed(key, &binary, signature.as_ref()));
        let mut swapped = binary.clone();
        swapped[5] ^= 1;
        assert!(!signed(key, &swapped, signature.as_ref()), "a replaced binary");
        assert!(!signed(&AGENT_SIGNING_KEY, &binary, signature.as_ref()), "another key's signature");
        assert!(!signed(key, &binary, &[]), "no signature");
        let mut elf = vec![0u8; 64];
        elf[18] = 62;
        assert!(built_for(&elf, "x86_64") && !built_for(&elf, "aarch64"), "the other architecture's binary");

        // Relayed only with both: the signature alone passes the other
        // architecture's signed binary, the architecture alone a replaced one.
        let elf_signature = pair.sign(&elf);
        assert!(relayable(key, &elf, elf_signature.as_ref(), "x86_64"));
        assert!(!relayable(key, &elf, elf_signature.as_ref(), "aarch64"));
        assert!(!relayable(key, &elf, signature.as_ref(), "x86_64"));
    }

    /// The limit only moves up, so raising it here cannot disturb another test.
    #[test]
    fn the_soft_open_file_limit_reaches_the_target_or_the_hard_one() {
        use rustix::process::{getrlimit, Resource};
        raise_open_files();
        let limit = getrlimit(Resource::Nofile);
        let wanted = limit.maximum.map_or(NOFILE_TARGET, |hard| hard.min(NOFILE_TARGET));
        assert!(
            limit.current.is_none_or(|soft| soft >= wanted),
            "soft limit {:?} below {wanted}",
            limit.current
        );
    }

    fn app(site: &str) -> App {
        App::new(Db::open(":memory:").unwrap(), site.into(), String::new(), tokio::sync::mpsc::channel(1).0)
    }

    /// The installer, under both of its names, byte for byte.
    ///
    /// `/install.sh` is the name the panel generated before the rename, and
    /// install commands live in shell histories, runbooks and issue threads long
    /// after the panel stops producing them. Dropping the path would break those
    /// on a machine nobody is watching, so the alias is served from the same
    /// handler rather than redirected -- a `curl` that does not follow redirects
    /// would still get an empty file.
    #[tokio::test]
    async fn the_installer_answers_under_its_old_name_too() {
        use axum::body::Body;
        use tower::ServiceExt;

        let script = include_str!("../install-agent.sh");
        assert!(script.contains("PROBE_TOKEN"), "the embedded file is the installer");
        let serve = |path: &'static str| {
            router(Arc::new(app("")))
                .oneshot(axum::http::Request::builder().uri(path).body(Body::empty()).unwrap())
        };
        for path in ["/install-agent.sh", "/install.sh"] {
            let res = serve(path).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK, "{path}");
            assert_eq!(res.headers()[header::CONTENT_TYPE], "text/x-shellscript", "{path}");
            let body = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
            assert_eq!(body.as_ref(), script.as_bytes(), "{path}");
        }
    }

    /// A request as a reverse proxy would forward it, or as it arrives with none
    /// in front.
    fn proto(forwarded: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(scheme) = forwarded {
            headers.insert("x-forwarded-proto", scheme.parse().unwrap());
        }
        headers
    }

    #[test]
    fn an_answer_marked_no_transform_is_left_uncompressed() {
        let json = |cache: Option<&'static str>| {
            let mut res = Response::new(axum::body::Body::from("x".repeat(1024)));
            res.headers_mut().insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
            if let Some(cache) = cache {
                res.headers_mut().insert(header::CACHE_CONTROL, cache.parse().unwrap());
            }
            res
        };
        assert!(compressible().should_compress(&json(None)));
        assert!(!compressible().should_compress(&json(Some("no-store, no-transform"))));
        assert!(!compressible().should_compress(&json(Some("No-Transform"))), "directives ignore case");
        assert!(
            compressible().should_compress(&json(Some("x-no-transform-ext"))),
            "only the directive itself"
        );
    }

    /// Whichever wildcard this kernel supports must parse and carry the default
    /// port; a typo here would surface only as a refused bind at startup.
    #[test]
    fn the_default_listener_is_a_wildcard_on_the_default_port() {
        let addr: SocketAddr = default_listen().parse().expect("the default must parse");
        assert!(addr.ip().is_unspecified(), "{addr}");
        assert_eq!(addr.port(), 28_080);
    }

    #[test]
    fn an_expired_node_that_is_still_up_rolls_forward_whole_cycles() {
        let d = |s: &str| s.parse::<Date>().unwrap();
        // One day past a monthly expiry: the next month, clamped to its end.
        assert_eq!(renewed(d("2026-01-31"), "monthly", d("2026-02-01")), Some(d("2026-02-28")));
        // Years overdue: cycles are added until the date is in the future.
        assert_eq!(renewed(d("2024-03-10"), "yearly", d("2026-08-28")), Some(d("2027-03-10")));
        // A length without a name rolls the same way.
        assert_eq!(renewed(d("2026-03-10"), "60m", d("2026-08-28")), Some(d("2031-03-10")));
        // Not yet due, and one-off billing: both left unchanged.
        assert_eq!(renewed(d("2026-09-01"), "monthly", d("2026-08-28")), None);
        assert_eq!(renewed(d("2020-01-01"), "once", d("2026-08-28")), None);
    }

    /// Only a node still reporting has evidently been paid for; one that is down
    /// may have been let go, and rolling it would hide that.
    #[test]
    fn only_an_online_node_is_renewed() {
        let app = app("");
        let yesterday = crate::clock::today().yesterday().unwrap().to_string();
        let mut ids = Vec::new();
        for name in ["up", "down"] {
            let id = app
                .db
                .create_node(
                    &db::Node { name: name.into(), billing_cycle: "monthly".into(), ..Default::default() },
                    name,
                )
                .unwrap();
            app.db.set_expiry(id, &yesterday).unwrap();
            ids.push(id);
        }
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        app.agents.write().unwrap().insert(ids[0], Agent::new(1, tx));
        renew_online_nodes(&app).unwrap();
        let expiry = |id| app.db.node(id).unwrap().unwrap().expires_at.unwrap();
        assert!(expiry(ids[0]) > yesterday, "the online node rolls forward");
        assert_eq!(expiry(ids[1]), yesterday, "the offline one is left to lapse");
    }

    /// The hour is the local one, which in a half-hour zone is not UTC's.
    #[test]
    fn housekeeping_wakes_on_the_local_hour() {
        let india = jiff::tz::TimeZone::fixed(jiff::tz::Offset::from_seconds(5 * 3_600 + 1_800).unwrap());
        let at = |h, m, s| {
            let clock = india.to_zoned_datetime(jiff::civil::DateTime::new(2026, 9, 23, h, m, s, 0).unwrap());
            until_next_hour(clock.unwrap()).as_secs()
        };
        assert_eq!(at(23, 59, 30), 30, "the midnight pass lands as the date changes");
        assert_eq!(at(10, 0, 0), 3_600);
    }

    #[tokio::test]
    async fn an_unknown_api_path_is_a_404_not_the_single_page_app() {
        let app = Arc::new(app("http://localhost:8080"));
        let spa = |p: &str| frontend::serve(State(app.clone()), HeaderMap::new(), p.parse::<Uri>().unwrap());

        // The case that would conceal a misconfigured OAuth callback.
        assert_eq!(spa("/api/oauth_callback?code=x").await.status(), StatusCode::NOT_FOUND);
        assert_eq!(spa("/api/nope").await.status(), StatusCode::NOT_FOUND);
        assert_eq!(spa("/api").await.status(), StatusCode::NOT_FOUND);

        // Client-side routes still fall through to the app.
        assert_eq!(spa("/admin/nodes").await.status(), StatusCode::OK);
        // The panel's entry is a redirect to its first page, keeping the query.
        let entry = spa("/admin?login_error=x").await;
        assert_eq!(entry.headers()[axum::http::header::LOCATION], "/admin/nodes?login_error=x");
        assert_eq!(spa("/").await.status(), StatusCode::OK);
        // A path merely beginning with "api" is not an API path.
        assert_eq!(spa("/apiary").await.status(), StatusCode::OK);
    }

    /// A build writes hashed filenames under `assets/`, so a miss there means a
    /// tab left open across a deploy. Answering with index.html would hand a
    /// script tag HTML, failing on MIME type long after the request that caused
    /// it. Both bundles share the same fallback, so both must refuse.
    #[tokio::test]
    async fn a_missing_hashed_asset_is_a_404_not_the_single_page_app() {
        let app = Arc::new(app("http://localhost:8080"));
        let spa = |p: &str| frontend::serve(State(app.clone()), HeaderMap::new(), p.parse::<Uri>().unwrap());

        assert_eq!(spa("/assets/index-STALE.js").await.status(), StatusCode::NOT_FOUND);
        assert_eq!(spa("/admin/assets/index-STALE.js").await.status(), StatusCode::NOT_FOUND);

        // A route merely beginning with those letters is still a route.
        assert_eq!(spa("/assetsomething").await.status(), StatusCode::OK);
        // A deep client route still reloads into the app.
        assert_eq!(spa("/node/7").await.status(), StatusCode::OK);
    }

    /// What determines the Secure flag: `--site` when set, otherwise the request
    /// -- the default ip:port deployment, where the hub does not know its own
    /// address.
    #[test]
    fn the_cookie_flag_follows_site_when_it_is_set_and_the_request_when_it_is_not() {
        // Local development: no Secure flag, or the browser discards the cookie
        // entirely.
        for local in ["http://127.0.0.1:28080", "http://localhost:28080", "http://[::1]:28080"] {
            assert!(!app(local).secure_cookies(&proto(None)), "{local}");
            assert!(!exposed_over_plain_http(local), "{local} is not exposed");
        }
        // A configured --site takes precedence over the request in both
        // directions: operator configuration outranks a client-settable header.
        assert!(app("https://hub.example.com").secure_cookies(&proto(Some("http"))));
        assert!(!app("http://hub.example.com").secure_cookies(&proto(Some("https"))));
        assert!(!exposed_over_plain_http("https://m.example.com"));
        // A registered name is not an address however it begins: reading one as
        // loopback would suppress the plaintext-cookie warning.
        assert!(exposed_over_plain_http("http://127.example.com"));
        assert!(exposed_over_plain_http("http://127.0.0.1.nip.io"));
        // Nor is userinfo an address: the host follows the '@', and reading the
        // part before it as loopback suppresses the same warning.
        assert!(exposed_over_plain_http("http://127.0.0.1:28080@hub.example.com"));
        assert!(!app("http://127.0.0.1:28080@hub.example.com").secure_cookies(&proto(None)));

        // Without --site the request's headers are the only indication of scheme.
        let bare = app("");
        assert!(!bare.secure_cookies(&proto(None)), "plain HTTP, answered directly");
        assert!(bare.secure_cookies(&proto(Some("https"))));
        // Chained proxies append, so the browser's own hop is the first value.
        assert!(bare.secure_cookies(&proto(Some("https, http"))));
        assert!(!bare.secure_cookies(&proto(Some("http, https"))));

        // A TLS edge ahead of nginx's `X-Forwarded-Proto $scheme`: the header
        // reads http, yet the browser is on https. Its own Origin says so on
        // every write, Cloudflare's CF-Visitor on every request.
        let with = |name: &str, value: &str| {
            let mut headers = proto(Some("http"));
            headers.insert(name.parse::<header::HeaderName>().unwrap(), value.parse().unwrap());
            headers
        };
        assert!(bare.secure_cookies(&with("origin", "https://hub.example.com")));
        assert!(bare.secure_cookies(&with("cf-visitor", r#"{"scheme":"https"}"#)));
        assert!(!bare.secure_cookies(&with("origin", "http://hub.example.com")));
        assert!(!bare.secure_cookies(&with("cf-visitor", r#"{"scheme":"http"}"#)));
        assert!(bare.secure_cookies(&with("cf-visitor", r#"{ "scheme": "https" }"#)), "re-serialized");
        assert!(!bare.secure_cookies(&with("origin", "null")));
    }

    /// The address reaches the rest of the hub the same way whether it came from
    /// the command line or the panel, and the command line wins when both are
    /// given -- it is the more explicit statement, and the one the unit file
    /// carries across upgrades.
    #[test]
    fn the_address_comes_from_the_flag_first_and_the_setting_second() {
        let configured = app("https://flag.example.com/");
        configured.db.set("site_url", "https://panel.example.com").unwrap();
        assert_eq!(configured.base_url(), "https://flag.example.com", "the flag wins, slash dropped");

        // No flag: the setting answers, which is the deployment that has a
        // domain and no wish to reinstall for it.
        let panel = app("");
        assert_eq!(panel.base_url(), "", "nothing configured");
        panel.db.set("site_url", "https://panel.example.com").unwrap();
        assert_eq!(panel.base_url(), "https://panel.example.com");
        // Read on every call, so a save takes effect without a restart, and the
        // trailing slash a reader might paste is not part of the address.
        panel.db.set("site_url", "https://other.example.com/").unwrap();
        assert_eq!(panel.base_url(), "https://other.example.com");

        // The cookie flag follows the same address, so an https setting makes a
        // session Secure even when the request itself says nothing.
        assert!(panel.secure_cookies(&proto(None)));
        assert!(panel.oidc_address_ok());
        // A flag in the clear is still the operator's word, and OIDC is off
        // there: its `redirect_uri` would put the code on the wire.
        assert!(!app("http://hub.example.com").oidc_address_ok());
        assert!(!app("").oidc_address_ok(), "an unknown address is not an https one");
    }

    /// The same question the cookie flag asks, from the request alone: the one
    /// signal a `site_url` save is allowed to depend on.
    #[test]
    fn a_request_knows_whether_it_arrived_over_https() {
        assert!(!request_is_https(&proto(None)));
        assert!(request_is_https(&proto(Some("https"))));
        let with = |name: &str, value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(name.parse::<header::HeaderName>().unwrap(), value.parse().unwrap());
            headers
        };
        assert!(request_is_https(&with("origin", "https://hub.example.com")));
        assert!(!request_is_https(&with("origin", "http://hub.example.com")));
        assert!(request_is_https(&with("cf-visitor", r#"{"scheme":"https"}"#)));
        assert!(!request_is_https(&with("cf-visitor", "null")));
    }

    /// A hub serving in the clear must report it, and a wildcard listener is not
    /// an address anyone can open. Both concern the URL the hub advertises, which
    /// is `--site` only when one is set.
    #[test]
    fn the_advertised_url_resolves_a_wildcard_listener_and_defers_to_site() {
        let listen = |s: &str| s.parse::<SocketAddr>().unwrap();
        assert_eq!(
            advertised_url("https://hub.example.com", listen("127.0.0.1:28080")),
            "https://hub.example.com"
        );
        assert_eq!(advertised_url("", listen("127.0.0.1:9911")), "http://127.0.0.1:9911");
        assert_eq!(advertised_url("", listen("[::1]:9911")), "http://[::1]:9911");
        // Genuinely in the clear: warn, and still no Secure flag, which is what
        // makes the warning worth printing.
        for remote in ["http://203.0.113.10:28080", "http://hub.example.com"] {
            assert!(!app(remote).secure_cookies(&proto(None)), "{remote}");
            assert!(exposed_over_plain_http(remote), "{remote} is exposed");
        }

        let resolved = advertised_url("", listen("0.0.0.0:28080"));
        assert!(resolved.starts_with("http://") && resolved.ends_with(":28080"), "{resolved}");
        // A host with no outbound route keeps the wildcard, there being nothing
        // else to print; anywhere else the wildcard must not appear.
        if outbound_ip().is_some() {
            assert!(!resolved.contains("0.0.0.0"), "{resolved}");
            assert!(exposed_over_plain_http(&resolved), "{resolved} is exposed");
        }
    }

    #[test]
    fn the_public_page_is_off_unless_it_is_switched_on() {
        let app = app("http://x");
        assert!(!app.public_page(), "a fresh hub must not publish itself");
        app.db.set("public_page", "on").unwrap();
        assert!(app.public_page());
        app.db.set("public_page", "off").unwrap();
        assert!(!app.public_page());
    }

    /// A stream that ends immediately, standing in for a release.
    struct Nothing;

    impl futures_core::Stream for Nothing {
        type Item = ();

        fn poll_next(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<()>> {
            std::task::Poll::Ready(None)
        }
    }

    /// Without a timer hyper would wait for a request head forever, both on a
    /// fresh connection and between keep-alive requests.
    #[tokio::test(start_paused = true)]
    async fn a_connection_without_a_request_head_is_closed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, Router::new()));
        let mut silent = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut kept = tokio::net::TcpStream::connect(addr).await.unwrap();
        kept.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
        let mut answer = [0; 12];
        kept.read_exact(&mut answer).await.unwrap();
        assert_eq!(&answer, b"HTTP/1.1 404");
        for (name, conn) in [("silent", &mut silent), ("kept alive", &mut kept)] {
            let mut rest = Vec::new();
            let closed =
                tokio::time::timeout(std::time::Duration::from_secs(31), conn.read_to_end(&mut rest)).await;
            assert!(matches!(closed, Ok(Ok(_))), "the {name} connection is still open");
        }
    }

    /// The gate is worthless if the permit is released when the handler returns:
    /// the head is built in microseconds while the 1.8 MB behind it is the cost.
    /// The permit therefore outlives the handler, and -- since "until the last
    /// byte" is the client's decision -- no longer than RELAY_DEADLINE.
    #[tokio::test(start_paused = true)]
    async fn a_relay_permit_follows_the_body_but_not_past_the_deadline() {
        let queued: Vec<_> =
            (1..RELAY_SLOTS).map(|_| RELAY_GATE.try_acquire().expect("up to the limit")).collect();
        let body = metered(Nothing, RELAY_GATE.try_acquire().expect("the last slot"));
        tokio::task::yield_now().await;
        assert!(RELAY_GATE.try_acquire().is_err(), "every slot is taken");

        // A body that ends, or a connection that dies, returns the slot
        // immediately rather than waiting out the deadline.
        drop(body);
        tokio::task::yield_now().await;
        let finished = RELAY_GATE.try_acquire().expect("a finished download gives its slot back");
        drop(finished);

        // A client that accepts the response and then reads nothing never polls
        // the body, so the body cannot time itself out. Only an independent timer
        // can, which is why the permit does not travel with it.
        let stalled = metered(Nothing, RELAY_GATE.try_acquire().expect("the last slot"));
        tokio::task::yield_now().await;
        assert!(RELAY_GATE.try_acquire().is_err());
        tokio::time::advance(RELAY_DEADLINE + std::time::Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(RELAY_GATE.try_acquire().is_ok(), "a transfer that never finishes still gives its slot back");
        drop((stalled, queued));
    }

    /// The source a hub reads releases from: the installer's flag, else the
    /// panel's setting, else this project's own GitHub page -- in that order, and
    /// each normalised to a bare base.
    #[test]
    fn the_release_source_is_the_installers_then_the_panels_then_github() {
        let plain = app("");
        assert_eq!(release_source(&plain), official_release_base());

        plain.db.set("release_source", "  https://dl.example.com/vps-probe/  ").unwrap();
        assert_eq!(release_source(&plain), "https://dl.example.com/vps-probe", "trimmed to a bare base");
        // Cleared in the panel, which stores an empty string rather than removing
        // the row.
        plain.db.set("release_source", "").unwrap();
        assert_eq!(release_source(&plain), official_release_base());

        // The command line wins even over a stored value: the installer wrote it
        // into the unit file, and the panel refuses to edit the setting there.
        let mut pinned = app("");
        pinned.release_base = "https://mirror.internal/probe/".into();
        pinned.db.set("release_source", "https://dl.example.com/vps-probe").unwrap();
        assert_eq!(release_source(&pinned), "https://mirror.internal/probe");
    }

    /// The proxy is a hub setting rather than an install-command argument, and it
    /// is written for github.com alone: a mirror states its own address, which a
    /// prefix in front of github.com cannot help with. A trailing slash in the
    /// setting must not become a double slash the proxy will not match.
    #[test]
    fn a_github_proxy_prefixes_the_official_source_and_nothing_else() {
        let app = app("");
        let direct = version_url(&app);
        assert_eq!(
            direct, "https://github.com/imlilian/vps-probe/releases/latest/download/versions.json",
            "the same URL this built before the source became a setting"
        );

        for set in ["https://ghfast.top", "https://ghfast.top/", "  https://ghfast.top/  "] {
            app.db.set("github_proxy", set).unwrap();
            assert_eq!(version_url(&app), format!("https://ghfast.top/{direct}"), "{set:?}");
        }
        // The assets follow the versions URL, so the prefix survives into the
        // directory the binary is fetched from.
        let base = asset_base(&version_url(&app), "");
        assert_eq!(base, "https://ghfast.top/https://github.com/imlilian/vps-probe/releases/latest/download");
        assert_eq!(
            release_url(&base, "x86_64"),
            format!(
                "https://ghfast.top/{}/probe-agent-x86_64-unknown-linux-musl",
                direct.strip_suffix("/versions.json").unwrap()
            ),
            "the relay keeps fetching what install-hub.sh fetched"
        );

        // A mirror is never proxied, proxy or no proxy.
        app.db.set("release_source", "https://dl.example.com/vps-probe").unwrap();
        assert_eq!(version_url(&app), "https://dl.example.com/vps-probe/versions.json");

        app.db.set("release_source", "").unwrap();
        app.db.set("github_proxy", "").unwrap();
        assert_eq!(version_url(&app), direct);
    }

    /// The official source is recognised in both shapes a person types, so that
    /// storing the versions file's name does not quietly switch the panel's GitHub
    /// proxy off.
    #[test]
    fn the_official_source_is_recognised_with_or_without_the_versions_file() {
        let base = official_release_base();
        assert!(is_official(&base));
        assert!(is_official(&format!("{base}/")));
        assert!(is_official(&format!("  {base}/versions.json  ")));
        assert!(!is_official("https://dl.example.com/vps-probe"));
        assert!(!is_official(""));
    }

    /// The three shapes a source can have: GitHub's, a mirror publishing under a
    /// per-release directory it names in `download`, and one that only has the
    /// file names under the versions file's own directory.
    #[test]
    fn the_versions_url_and_asset_directory_follow_the_source() {
        let app = app("");
        // A source written as the versions file itself is the same source.
        assert_eq!(
            version_url_for(&app, "https://dl.example.com/vps-probe/versions.json"),
            "https://dl.example.com/vps-probe/versions.json"
        );
        assert_eq!(
            version_url_for(&app, "https://dl.example.com/vps-probe/"),
            "https://dl.example.com/vps-probe/versions.json"
        );
        assert_eq!(
            asset_base("https://dl.example.com/vps-probe/versions.json", ""),
            "https://dl.example.com/vps-probe"
        );
        // `download` is where this release's files are, and it wins over the
        // directory the file came from -- the only way a forge that publishes
        // under /releases/download/<tag>/ can be served at all.
        assert_eq!(
            asset_base("https://gitea.internal/probe/versions.json", "https://dl.example.com/probe/v1.1.0/"),
            "https://dl.example.com/probe/v1.1.0"
        );
        assert_eq!(
            release_url("https://dl.example.com/probe/v1.1.0", "aarch64"),
            "https://dl.example.com/probe/v1.1.0/probe-agent-aarch64-unknown-linux-musl"
        );
    }

    /// What a parsed `versions.json` amounts to, and what a file that does not say
    /// -- or is not one -- leaves the panel with.
    #[test]
    fn a_versions_file_falls_back_to_the_tag_for_what_it_does_not_say() {
        let read = |body: &str| {
            serde_json::from_str::<ReleaseVersions>(body)
                .ok()
                .map(|v| interpreted(v, 7, "https://dl.example.com/p/"))
        };
        let full = read(
            r#"{"tag":"v1.1.0","hub":"1.2.0","agent":"1.1.0","download":"https://dl.example.com/v1.1.0"}"#,
        )
        .unwrap();
        assert_eq!((full.tag.as_str(), full.hub.as_str(), full.agent.as_str()), ("1.1.0", "1.2.0", "1.1.0"));
        assert_eq!(full.download, "https://dl.example.com/v1.1.0");
        assert_eq!(full.read_at, 7);
        assert_eq!(full.source, "https://dl.example.com/p", "the answer remembers which source said it");

        // A release cut before the file carried versions, or a mirror that only
        // labels itself: the tag answers for both, as it did before the file.
        let labelled = read(r#"{"tag":"v1.1.0"}"#).unwrap();
        assert_eq!((labelled.hub.as_str(), labelled.agent.as_str()), ("1.1.0", "1.1.0"));
        // And a file without a tag leaves the two versions alone rather than
        // inventing one.
        assert_eq!(read(r#"{"hub":"1.2.0","agent":"1.1.0"}"#).unwrap().tag, "");

        assert_eq!(read("<html>404</html>"), None, "a proxy's error page is not a versions file");
        assert_eq!(read("null"), None);
    }

    /// A lookup nobody can refresh must not hide an update all day, a panel left
    /// open on a screen must not ask the source on every load, and the asset
    /// directory must not survive a release by hours.
    #[test]
    fn a_release_lookup_is_held_for_six_hours_and_a_failed_one_for_ten_minutes() {
        let now = crate::clock::stamp();
        const SRC: &str = "https://dl.example.com/p";
        let read = |read_at, hub: &str, agent: &str| Releases {
            read_at,
            hub: hub.into(),
            agent: agent.into(),
            source: SRC.into(),
            ..Default::default()
        };
        let fresh = |held: &Releases, max_age| fresh_enough(held, now, max_age, SRC);
        assert!(!fresh(&Releases::default(), RELEASES_FRESH), "nothing has been read yet");
        assert!(fresh(&read(now - 5 * 3600, "1.2.0", "1.1.0"), RELEASES_FRESH));
        assert!(!fresh(&read(now - 7 * 3600, "1.2.0", "1.1.0"), RELEASES_FRESH));
        assert!(fresh(&read(now - 300, "", ""), RELEASES_FRESH), "a failure is held briefly");
        assert!(!fresh(&read(now - 1200, "1.2.0", ""), RELEASES_FRESH), "half an answer is a failure");
        assert!(
            !fresh(&read(now + 3600, "1.2.0", "1.1.0"), RELEASES_FRESH),
            "read before the clock was set back"
        );
        // The relay's window is minutes, not hours: `download` names one release's
        // directory, so a stale answer would hand the previous agent to every node.
        assert!(!fresh(&read(now - 600, "1.2.0", "1.1.0"), RELEASE_ASSET_FRESH));
        assert!(fresh(&read(now - 60, "1.2.0", "1.1.0"), RELEASE_ASSET_FRESH));
        // And a failure is never held longer than the caller wanted.
        assert!(!fresh(&read(now - 60, "", ""), 30));
        // An answer about a source this hub no longer uses is not an answer at all,
        // however recent: a save that changes the source must take effect at once.
        let elsewhere =
            Releases { source: "https://other.example.com/p".into(), ..read(now, "1.2.0", "1.1.0") };
        assert!(!fresh_enough(&elsewhere, now, RELEASES_FRESH, SRC), "the answer belongs to another source");
        assert!(
            fresh_enough(&read(now, "1.2.0", "1.1.0"), now, RELEASES_FRESH, "https://dl.example.com/p/"),
            "a trailing slash is the same source"
        );
    }

    #[test]
    fn first_run_sets_a_password_once_and_leaves_it_alone_after() {
        let app = app("http://x");
        first_run(&app, "http://x").unwrap();
        let hash = app.db.get("admin_password_hash").unwrap();
        assert!(hash.starts_with("$argon2"));
        assert_eq!(app.db.get("password_generated").as_deref(), Some("on"), "printed, not chosen");
        first_run(&app, "http://x").unwrap();
        assert_eq!(app.db.get("admin_password_hash").unwrap(), hash, "must not rotate on restart");

        app.db.create_session("s", i64::MAX).unwrap();
        new_password(&app.db).unwrap();
        assert_ne!(app.db.get("admin_password_hash").unwrap(), hash, "a reset must rotate it");
        assert_eq!(app.db.get("password_generated").as_deref(), Some("on"), "and it is printed too");
        assert!(!app.db.session_valid("s"), "a reset must sign every session out");
    }
}
