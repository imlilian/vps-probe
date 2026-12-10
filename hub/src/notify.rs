//! Outbound alerts through a Telegram bot, a webhook with a JSON body template, an
//! SMTP relay, or any combination of them. Channels are read from the settings at
//! send time, so a panel edit applies to the next alert.
//!
//! Events: a node going offline and returning, a billing period's traffic
//! crossing the threshold and the full allowance, expiry dates approaching or
//! rolled forward, and a sign-in to the panel.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::IpAddr;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Result;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use jiff::civil::Date;
use jiff::ZonedDateTime;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::api::{answer, Admin};
use crate::{App, Shared};

/// One alert. `node` lists the node names it concerns, comma-separated, and is
/// empty for a sign-in.
#[derive(Debug, Clone, Default)]
pub struct Note {
    pub event: &'static str,
    pub node: String,
    pub title: String,
    pub message: String,
    /// Unix seconds, stamped when queued: delivery can trail the event by minutes
    /// while a channel is retried.
    pub time: i64,
}

/// Alerts awaiting delivery. A channel that stays down holds each alert for
/// about a minute per channel (`ATTEMPTS` × the 15 s client timeout plus the
/// pauses), so the queue can fill; beyond it alerts are dropped with a warning
/// rather than held in memory without bound.
pub const QUEUE: usize = 64;
const ATTEMPTS: u32 = 3;
const RETRY: Duration = Duration::from_secs(10);

/// Nodes listed in one alert before the rest are only counted. Discord rejects a
/// message over 2000 characters and WeCom one over 2048 bytes, and an outage on
/// the hub's side names every node at once; twenty lines of typical names stay
/// within both.
const LISTED: usize = 20;

/// How often connectivity and traffic are examined. An offline alert therefore
/// trails the grace period by at most this interval.
const SWEEP: Duration = Duration::from_secs(30);

/// A node that returned from an absence longer than the grace period within
/// `FLAP_WINDOW` of going away again is flapping, and that absence is reported
/// only once it lasts `FLAP_GRACE`. Simulated over an hour at the default grace,
/// a node up for one minute and down for four otherwise sends 23 alerts.
const FLAP_WINDOW: i64 = 3_600;
const FLAP_GRACE: i64 = 1_800;

pub const DEFAULT_BODY: &str =
    r#"{"event":"{{event}}","node":"{{node}}","title":"{{title}}","message":"{{message}}"}"#;
pub const DEFAULT_TEXT: &str = "{{title}}\n{{message}}";
/// Mail carries its own subject line, so the title is not repeated in the body:
/// the notification shade shows the subject and the first line of the body, and
/// the same text twice reads as an error.
pub const DEFAULT_MAIL_SUBJECT: &str = "{{title}}";
pub const DEFAULT_MAIL_TEXT: &str = "{{message}}\n\n{{site}} · {{time}}";

/// Feishu (Lark) custom bot, as an interactive card: the coloured header carries
/// the alert, the body the detail, the footer which hub it came from.
const FEISHU_CARD: &str = r#"{"msg_type":"interactive","card":{"config":{"wide_screen_mode":true},"header":{"template":"orange","title":{"tag":"plain_text","content":"{{title}}"}},"elements":[{"tag":"div","text":{"tag":"lark_md","content":"{{message}}"}},{"tag":"hr"},{"tag":"note","elements":[{"tag":"plain_text","content":"{{site}} · {{time}}"}]}]}}"#;
/// The same service without a card, for a group whose readers prefer one line.
const FEISHU_TEXT: &str = r#"{"msg_type":"text","content":{"text":"{{title}}\n{{message}}"}}"#;
const DINGTALK: &str = r#"{"msgtype":"markdown","markdown":{"title":"{{title}}","text":"**{{title}}**\n\n{{message}}\n\n{{site}} · {{time}}"}}"#;
const WECOM: &str =
    r#"{"msgtype":"markdown","markdown":{"content":"**{{title}}**\n{{message}}\n\n{{site}} · {{time}}"}}"#;
/// Slack and Discord read one field and ignore everything else. Bark turns
/// `title` into the notification's own title and `body` into its text.
const SLACK: &str = r#"{"text":"{{title}}\n{{message}}"}"#;
const DISCORD: &str = r#"{"content":"{{title}}\n{{message}}"}"#;
const BARK: &str = r#"{"title":"{{title}}","body":"{{message}}","group":"{{site}}"}"#;

/// The bodies the panel offers as starting points, in the order it lists them.
///
/// One default body cannot serve these receivers: Feishu, DingTalk and WeCom
/// accept nothing but their own envelope and answer a flat object with an error,
/// while Slack, Discord and Bark read one named field. The default therefore
/// stays the flat cross-receiver object -- the shape a generic receiver, a
/// script of one's own, or an ntfy topic can read -- and these are pasted one at
/// a time by the operator who needs one.
///
/// They live here rather than in the panel because the renderer is here: every
/// one of them is held to [`setting_error`] and to [`render`] by the tests
/// below, so a template that would arrive as broken JSON fails the build rather
/// than an alert. Kept to one line each, since the preview pretty-prints what
/// the field holds.
///
/// None of them signs its request. Feishu's 签名校验 and DingTalk's 加签 are an
/// HMAC over a timestamp and the shared secret, recomputed for every request,
/// and a fixed body with fixed headers cannot carry one: a bot that offers it
/// has to be held to a keyword or an IP allow-list instead.
pub const PRESETS: [(&str, &str); 8] = [
    ("通用 JSON（自定字段）", DEFAULT_BODY),
    ("飞书 卡片", FEISHU_CARD),
    ("飞书 纯文本", FEISHU_TEXT),
    ("钉钉 Markdown", DINGTALK),
    ("企业微信 Markdown", WECOM),
    ("Slack", SLACK),
    ("Discord", DISCORD),
    ("Bark", BARK),
];

/// Numeric settings as `(key, min, max, default, the panel's name for it)`.
const NUMBERS: [(&str, i64, i64, i64, &str); 3] = [
    // Minutes a node may stay away before it is reported. Agents reconnect within
    // seconds of a network or hub interruption, which one minute already covers.
    // Capped at FLAP_GRACE: a longer grace would outwait a flapping node too, and
    // the absence clock, kept in memory, restarts with the hub, so every restart
    // during an outage would delay its alert by up to one more grace period.
    // Nodes expected to stay down for hours have their alerts switched off.
    ("notify_grace", 1, FLAP_GRACE / 60, 3, "离线宽限期"),
    // Percent of the allowance that raises the first traffic alert; 0 disables
    // traffic alerts.
    ("notify_traffic", 0, 100, 80, "流量提醒"),
    // Days ahead an expiry is listed; 0 disables both expiry reminders and
    // renewal notices.
    ("notify_expiry", 0, 365, 7, "到期提醒"),
];

/// Credentials, reported to the panel only as set or unset. A webhook URL is
/// commonly the credential itself (Discord, Slack, DingTalk, WeCom, Bark).
const SECRETS: [&str; 4] =
    ["notify_telegram_token", "notify_webhook_url", "notify_webhook_headers", "notify_smtp_password"];

/// The most recipients one mail may carry. A relay refuses a long list rather than
/// the message; this keeps the card from becoming a mailing list.
const MAIL_RECIPIENTS: usize = 10;

fn number(app: &App, key: &str) -> i64 {
    let (_, min, max, default, _) =
        NUMBERS.iter().copied().find(|(k, ..)| *k == key).expect("a numeric setting");
    app.db.get(key).and_then(|v| v.parse().ok()).filter(|n| (min..=max).contains(n)).unwrap_or(default)
}

/// The mail relay's protection, defaulting to implicit TLS: the one that encrypts
/// from the first byte, and the one RFC 8314 puts submission on.
fn security(app: &App) -> crate::smtp::Security {
    app.db
        .get("notify_smtp_security")
        .and_then(|v| crate::smtp::Security::parse(v.trim()))
        .unwrap_or(crate::smtp::Security::Tls)
}

/// The recipients in `notify_smtp_to`, one per line or comma: what a person types
/// into a box, in either shape.
fn mailboxes(value: &str) -> Vec<String> {
    value.split([',', ';', '\n', '\r']).map(str::trim).filter(|a| !a.is_empty()).map(str::to_owned).collect()
}

/// Whether one recipient is plausible as a mailbox. Deliberately loose -- a relay
/// may accept local addresses a stricter pattern would reject -- and strict about
/// the two things that would corrupt the envelope command it goes into.
fn mailbox(value: &str) -> bool {
    let value = value.trim();
    let address = match (value.rfind('<'), value.rfind('>')) {
        (Some(open), Some(close)) if close > open => &value[open + 1..close],
        (None, None) => value,
        _ => return false,
    };
    let mut parts = address.split('@');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(local), Some(domain), None) => {
            !local.is_empty()
                && !domain.is_empty()
                && !address.chars().any(|c| c.is_whitespace() || c == '<' || c == '>' || c == ',')
        }
        _ => false,
    }
}

fn setting(app: &App, key: &str) -> Option<String> {
    app.db.get(key).filter(|v| !v.is_empty())
}

/// A template setting, where empty means `default`.
fn template(app: &App, key: &str, default: &str) -> String {
    setting(app, key).unwrap_or_else(|| default.into())
}

/// The notification half of `GET /api/settings`, defaults filled in so that the
/// panel can echo every value back unchanged.
pub fn settings(app: &App, out: &mut serde_json::Map<String, Value>) {
    for (key, ..) in NUMBERS {
        out.insert(key.into(), json!(number(app, key).to_string()));
    }
    let login = if app.db.get("notify_login").as_deref() == Some("off") { "off" } else { "on" };
    out.insert("notify_login".into(), json!(login));
    out.insert("notify_telegram_chat".into(), json!(app.db.get("notify_telegram_chat").unwrap_or_default()));
    out.insert("notify_telegram_text".into(), json!(template(app, "notify_telegram_text", DEFAULT_TEXT)));
    out.insert("notify_webhook_body".into(), json!(template(app, "notify_webhook_body", DEFAULT_BODY)));
    out.insert("notify_smtp_host".into(), json!(app.db.get("notify_smtp_host").unwrap_or_default()));
    // The two fields with a value the stored row does not always carry: an empty
    // row means the default, and answering "" would have the panel show a blank
    // box for a working configuration. Both are what this hub would use.
    out.insert(
        "notify_smtp_port".into(),
        json!(app.db.get("notify_smtp_port").filter(|p| !p.is_empty()).unwrap_or_else(|| "465".into())),
    );
    out.insert("notify_smtp_security".into(), json!(security(app).name().to_owned()));
    out.insert("notify_smtp_user".into(), json!(app.db.get("notify_smtp_user").unwrap_or_default()));
    out.insert("notify_smtp_from".into(), json!(app.db.get("notify_smtp_from").unwrap_or_default()));
    out.insert("notify_smtp_to".into(), json!(app.db.get("notify_smtp_to").unwrap_or_default()));
    out.insert(
        "notify_smtp_subject".into(),
        json!(template(app, "notify_smtp_subject", DEFAULT_MAIL_SUBJECT)),
    );
    out.insert("notify_smtp_text".into(), json!(template(app, "notify_smtp_text", DEFAULT_MAIL_TEXT)));
    for key in SECRETS {
        out.insert(format!("{key}_set"), json!(setting(app, key).is_some()));
    }
}

/// Why a notification setting cannot be stored, or `None` when it can.
pub fn setting_error(key: &str, value: &str) -> Option<String> {
    if let Some((_, min, max, _, label)) = NUMBERS.iter().find(|(k, ..)| *k == key) {
        let fits = value.parse::<i64>().is_ok_and(|n| (*min..=*max).contains(&n));
        return (!fits).then(|| format!("{label}要填 {min} 到 {max} 之间的整数"));
    }
    let only = |s: &str, extra: &[u8]| {
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let problem = match key {
        "notify_login" => (!matches!(value, "on" | "off")).then_some("登录提醒只能是 on 或 off"),
        "notify_webhook_headers" => return parse_headers(value).err(),
        // Empty clears a channel's field, or restores a template's default.
        "notify_telegram_token"
        | "notify_telegram_chat"
        | "notify_webhook_url"
        | "notify_telegram_text"
        | "notify_webhook_body"
            if value.is_empty() =>
        {
            None
        }
        "notify_telegram_text" => None,
        // Interpolated into the request path, so only the shape BotFather issues
        // is accepted.
        "notify_telegram_token" => {
            (!value.split_once(':').is_some_and(|(id, secret)| digits(id) && only(secret, b"_-")))
                .then_some("Telegram Bot Token 的格式应为 123456:ABC-DEF")
        }
        "notify_telegram_chat" => {
            let valid = match value.strip_prefix('@') {
                Some(name) => only(name, b"_"),
                None => digits(value.strip_prefix('-').unwrap_or(value)),
            };
            (!valid).then_some("Telegram Chat ID 要填数字 ID 或 @用户名")
        }
        // Empty clears a channel's field, or restores a template's default -- and
        // for the two SMTP fields that carry a default, an empty row means the
        // default too, so a cleared box is not an error.
        "notify_smtp_host"
        | "notify_smtp_port"
        | "notify_smtp_security"
        | "notify_smtp_user"
        | "notify_smtp_password"
        | "notify_smtp_from"
        | "notify_smtp_to"
        | "notify_smtp_subject"
        | "notify_smtp_text"
            if value.is_empty() =>
        {
            None
        }
        // The host is joined into `connect` and into the TLS server name, so it is
        // a bare name or address: no scheme, no port, no path.
        "notify_smtp_host" => (value.chars().any(|c| c.is_whitespace() || "/@:?".contains(c)))
            .then_some("SMTP 服务器只填主机名或 IP，端口填在下一项"),
        "notify_smtp_port" if !value.is_empty() => {
            (!value.parse::<u16>().is_ok_and(|p| p > 0)).then_some("SMTP 端口要填 1 到 65535 之间的数字")
        }
        "notify_smtp_security" if !value.is_empty() => {
            crate::smtp::Security::parse(value).is_none().then_some("加密方式只能是 tls、starttls 或 none")
        }
        // The sender may be `name@host` or `Name <name@host>`; the envelope takes
        // the address inside the brackets and the header keeps both.
        "notify_smtp_from" => {
            (!mailbox(value)).then_some("发件人要写成 name@example.com，或 名称 <name@example.com>")
        }
        // Named in the answer, so the message is built rather than borrowed.
        "notify_smtp_to" => {
            let list = mailboxes(value);
            if list.len() > MAIL_RECIPIENTS {
                return Some(format!("收件人最多 {MAIL_RECIPIENTS} 个"));
            }
            if let Some(bad) = list.iter().find(|a| !mailbox(a)) {
                return Some(format!("收件人 {bad} 不是一个邮箱地址"));
            }
            None
        }
        // The account name and the password in any shape: the relay is the only
        // judge, and this end has nothing to check them against.
        "notify_smtp_user" | "notify_smtp_password" => None,
        "notify_smtp_subject" | "notify_smtp_text" => None,
        // Plain http is accepted: a relay on the hub's own host or network is a
        // common target, and only an admin can set this.
        "notify_webhook_url" => (!reqwest::Url::parse(value)
            .is_ok_and(|u| matches!(u.scheme(), "http" | "https")))
        .then_some("Webhook URL 必须以 http:// 或 https:// 开头"),
        "notify_webhook_body" => serde_json::from_str::<Value>(&render(value, &sample(), r#"s"i\te"#, true))
            .is_err()
            .then_some("Webhook 请求体填入内容后必须是合法的 JSON，占位符要放在引号里"),
        _ => return Some(format!("没有这个设置项：{key}")),
    };
    problem.map(Into::into)
}

/// Values that exercise every escape the body template must survive.
fn sample() -> Note {
    Note {
        event: "test",
        node: r#"a"b\c"#.into(),
        title: "{{message}}".into(),
        message: "line\nline".into(),
        ..Default::default()
    }
}

/// `Name: value`, one per line. Values are never echoed in an error: they are
/// typically the credential.
fn parse_headers(text: &str) -> Result<Vec<(HeaderName, HeaderValue)>, String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (name, value) = line.split_once(':').ok_or("Webhook 请求头每行要写成「名称: 值」")?;
            let name = HeaderName::try_from(name.trim())
                .map_err(|_| format!("Webhook 请求头名称 {:?} 不合法", name.trim()))?;
            let value = HeaderValue::try_from(value.trim())
                .map_err(|_| format!("Webhook 请求头 {name} 的值不合法"))?;
            Ok((name, value))
        })
        .collect()
}

/// Substitutes the placeholders in a single pass, JSON-escaping each value when
/// `json` is set so it is valid inside a string literal. A second pass would also
/// substitute placeholders contained in the inserted values, such as a node name.
fn render(template: &str, note: &Note, site: &str, json: bool) -> String {
    let time = clock(note.time);
    let fields = [
        ("{{event}}", note.event),
        ("{{node}}", note.node.as_str()),
        ("{{title}}", note.title.as_str()),
        ("{{message}}", note.message.as_str()),
        ("{{site}}", site),
        ("{{time}}", time.as_str()),
    ];
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(at) = rest.find("{{") {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        match fields.iter().find(|(key, _)| rest.starts_with(key)) {
            Some((key, value)) => {
                if json {
                    let quoted = Value::from(*value).to_string();
                    out.push_str(&quoted[1..quoted.len() - 1]);
                } else {
                    out.push_str(value);
                }
                rest = &rest[key.len()..];
            }
            None => {
                out.push_str("{{");
                rest = &rest[2..];
            }
        }
    }
    out.push_str(rest);
    out
}

enum Channel {
    Telegram { token: String, chat: String, text: String },
    Webhook { url: String, headers: String, body: String },
    Email { server: crate::smtp::Server, from: String, to: Vec<String>, subject: String, text: String },
}

impl Channel {
    fn name(&self) -> &'static str {
        match self {
            Channel::Telegram { .. } => "Telegram",
            Channel::Webhook { .. } => "Webhook",
            Channel::Email { .. } => "SMTP",
        }
    }
}

/// The panel's form, laid over the stored settings for one test. Every field is
/// optional because the panel sends only what it has: a secret comes back from the
/// hub blank, so an empty one there means "unchanged" rather than "cleared".
#[derive(Deserialize, Default)]
pub struct Draft {
    #[serde(default)]
    notify_telegram_token: Option<String>,
    #[serde(default)]
    notify_telegram_chat: Option<String>,
    #[serde(default)]
    notify_telegram_text: Option<String>,
    #[serde(default)]
    notify_webhook_url: Option<String>,
    #[serde(default)]
    notify_webhook_headers: Option<String>,
    #[serde(default)]
    notify_webhook_body: Option<String>,
    #[serde(default)]
    notify_smtp_host: Option<String>,
    #[serde(default)]
    notify_smtp_port: Option<String>,
    #[serde(default)]
    notify_smtp_security: Option<String>,
    #[serde(default)]
    notify_smtp_user: Option<String>,
    #[serde(default)]
    notify_smtp_password: Option<String>,
    #[serde(default)]
    notify_smtp_from: Option<String>,
    #[serde(default)]
    notify_smtp_to: Option<String>,
    #[serde(default)]
    notify_smtp_subject: Option<String>,
    #[serde(default)]
    notify_smtp_text: Option<String>,
}

impl Draft {
    /// A secret the panel did not retype, which leaves the stored one in force.
    fn keep(&self, stored: Option<String>, field: &Option<String>) -> Option<String> {
        match field {
            Some(typed) if !typed.trim().is_empty() => Some(typed.clone()),
            _ => stored,
        }
    }

    /// A field the panel echoes back: what it holds is the answer, empty included,
    /// because the operator can clear one and a test then has nothing to send.
    fn shown(stored: Option<String>, field: &Option<String>) -> Option<String> {
        field.clone().or(stored)
    }

    /// An empty template means the default one, as on the write side.
    fn template(&self, stored: String, field: &Option<String>) -> String {
        field.as_deref().filter(|t| !t.trim().is_empty()).map_or(stored, str::to_owned)
    }
}

/// The channels to send through: what the stored settings say, with `draft` laid
/// over them where the panel has one.
///
/// The draft is what makes a test possible before a save: the operator types a
/// token and a chat into the form, asks for a test, and gets Telegram's own answer
/// -- without a half-finished channel being written to the settings first, which is
/// what "save, then test" used to cost. Two fields decide whether a channel exists
/// in either source: Telegram's token and chat, Webhook's URL.
fn channels(app: &App, draft: Option<&Draft>) -> Vec<Channel> {
    let none = Draft::default();
    let draft = draft.unwrap_or(&none);
    let mut out = Vec::new();
    let (token, chat) = (
        draft.keep(setting(app, "notify_telegram_token"), &draft.notify_telegram_token),
        Draft::shown(setting(app, "notify_telegram_chat"), &draft.notify_telegram_chat),
    );
    if let (Some(token), Some(chat)) = (token, chat.filter(|c| !c.trim().is_empty())) {
        out.push(Channel::Telegram {
            token,
            chat,
            text: draft
                .template(template(app, "notify_telegram_text", DEFAULT_TEXT), &draft.notify_telegram_text),
        });
    }
    let url = draft.keep(setting(app, "notify_webhook_url"), &draft.notify_webhook_url);
    if let Some(url) = url {
        let headers = Draft::shown(
            Some(app.db.get("notify_webhook_headers").unwrap_or_default()),
            &draft.notify_webhook_headers,
        )
        .unwrap_or_default();
        out.push(Channel::Webhook {
            url,
            headers,
            body: draft
                .template(template(app, "notify_webhook_body", DEFAULT_BODY), &draft.notify_webhook_body),
        });
    }
    // A host and at least one recipient make a mail channel; the password does
    // not, since a relay on the hub's own network commonly takes none. The port
    // follows the protection chosen when it was left empty, because those two have
    // to agree and swapping 465 with 587 is the usual mistake.
    let host = Draft::shown(setting(app, "notify_smtp_host"), &draft.notify_smtp_host)
        .filter(|h| !h.trim().is_empty());
    let to = Draft::shown(setting(app, "notify_smtp_to"), &draft.notify_smtp_to).unwrap_or_default();
    let to = mailboxes(&to);
    if let (Some(host), true) = (host, !to.is_empty()) {
        let protection = draft
            .notify_smtp_security
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .and_then(crate::smtp::Security::parse)
            .unwrap_or_else(|| security(app));
        let port = Draft::shown(setting(app, "notify_smtp_port"), &draft.notify_smtp_port)
            .and_then(|p| p.trim().parse::<u16>().ok())
            .filter(|p| *p > 0)
            .unwrap_or(protection.default_port());
        let from = Draft::shown(setting(app, "notify_smtp_from"), &draft.notify_smtp_from)
            .map(|f| f.trim().to_owned())
            .filter(|f| !f.is_empty())
            // A relay that insists the sender be the authenticated account is the
            // common case, so an empty field means "the account".
            .unwrap_or_else(|| {
                Draft::shown(setting(app, "notify_smtp_user"), &draft.notify_smtp_user).unwrap_or_default()
            });
        out.push(Channel::Email {
            server: crate::smtp::Server {
                host: host.trim().to_owned(),
                port,
                security: protection,
                user: Draft::shown(setting(app, "notify_smtp_user"), &draft.notify_smtp_user)
                    .unwrap_or_default()
                    .trim()
                    .to_owned(),
                password: draft
                    .keep(setting(app, "notify_smtp_password"), &draft.notify_smtp_password)
                    .unwrap_or_default(),
            },
            from,
            to,
            subject: draft.template(
                template(app, "notify_smtp_subject", DEFAULT_MAIL_SUBJECT),
                &draft.notify_smtp_subject,
            ),
            text: draft
                .template(template(app, "notify_smtp_text", DEFAULT_MAIL_TEXT), &draft.notify_smtp_text),
        });
    }
    out
}

/// Why a delivery failed, and whether another attempt could change that. A
/// refused credential or a malformed request fails identically every time, and
/// retrying it would hold the queue for 20 s per alert.
///
/// `reason` is the far end's own answer, for the log; `shown` is what the panel
/// says, composed here from the status rather than quoted from the answer.
struct Failure {
    retry: bool,
    reason: String,
    shown: String,
}

/// The client alerts are sent with, separate from `App::http` because it must not
/// follow redirects. reqwest resends a POST answered with 301 or 302 as a GET
/// without its body, which the far end typically accepts: the panel would report
/// success while nothing arrives. A redirect to another host also withholds only
/// `Authorization` and cookies, so a credential header such as `X-Gotify-Key`
/// would follow it. Built on first use, so a hub without channels never
/// allocates it.
fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("http client")
    })
}

/// The longest one mail may take, whole: connecting, the TLS handshake, every
/// reply and the payload. Above the 15 s an HTTP channel gets, because a session
/// is several round trips, and below the queue's tolerance for a channel that is
/// merely slow.
const MAIL_BUDGET: u64 = 30;

async fn post(app: &App, channel: &Channel, note: &Note) -> Result<(), Failure> {
    let site = site_name(app);
    // Mail is its own protocol, so it leaves before the HTTP request is built --
    // and with a budget of its own: a relay that answers every step slowly would
    // otherwise hold the alert queue for minutes, where an HTTP channel is bounded
    // by its client's timeout.
    if let Channel::Email { server, from, to, subject, text } = channel {
        let message = crate::smtp::Message {
            from: from.clone(),
            to: to.clone(),
            subject: render(subject, note, &site, false),
            body: render(text, note, &site, false),
        };
        return match tokio::time::timeout(
            Duration::from_secs(MAIL_BUDGET),
            crate::smtp::send(server, &message),
        )
        .await
        {
            Ok(Ok(())) => Ok(()),
            Ok(Err(f)) => Err(Failure { retry: f.retry, reason: f.reason, shown: f.shown }),
            Err(_) => Err(Failure {
                retry: true,
                reason: format!("the SMTP session took longer than {MAIL_BUDGET} s"),
                shown: "邮件服务器太慢，这次没发出去".into(),
            }),
        };
    }
    let request = match channel {
        // Plain text: under a parse mode Telegram rejects a message whose node
        // name happens to contain markup.
        Channel::Telegram { token, chat, text } => client()
            .post(format!("https://api.telegram.org/bot{token}/sendMessage"))
            .json(&json!({"chat_id": chat, "text": render(text, note, &site, false)})),
        Channel::Webhook { url, headers, body } => {
            // `insert` into one map: `RequestBuilder::header` and `HeaderMap::extend`
            // both append, which would send a configured Content-Type alongside the
            // default instead of in its place.
            let mut map = HeaderMap::new();
            map.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            let headers = parse_headers(headers).map_err(|reason| Failure {
                retry: false,
                shown: reason.clone(),
                reason,
            })?;
            for (name, value) in headers {
                map.insert(name, value);
            }
            client().post(url).headers(map).body(render(body, note, &site, true))
        }
        // Handled above: a mail never reaches this match.
        Channel::Email { .. } => unreachable!("mail is delivered before the request is built"),
    };
    // The URL is stripped from the error: Telegram's carries the bot token and a
    // webhook's is often the credential, and the error reaches both the journal
    // and the panel.
    let mut response = request.send().await.map_err(|e| Failure {
        retry: true,
        shown: if e.is_timeout() { "请求超时" } else { "连不上对方服务器" }.into(),
        reason: format!("{:#}", anyhow::Error::from(e.without_url())),
    })?;
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    // The first chunk carries the reason (Telegram's `description`, Discord's
    // `message`) without reading an error page of arbitrary length.
    let head = response.chunk().await.ok().flatten().unwrap_or_default();
    let code = status.as_u16();
    let why = match (channel, code) {
        (_, 300..=399) => "地址发生了跳转，请填写跳转后的地址",
        (Channel::Telegram { .. }, 401 | 404) => "Bot Token 不对",
        (Channel::Telegram { .. }, 400) => "Chat ID 不对，或者 bot 还没有加入这个会话",
        (Channel::Telegram { .. }, 403) => "bot 被这个会话移除或屏蔽了",
        (_, 401 | 403) => "对方拒绝了鉴权，检查 URL 或请求头里的凭据",
        (_, 404) => "地址不存在，检查 URL",
        (_, 429) => "发送太频繁，被对方限流",
        (_, 500..) => "对方服务器出错",
        _ => "对方拒收了这条消息，检查请求体格式",
    };
    Err(Failure {
        retry: status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS,
        shown: format!("{why}（HTTP {code}）"),
        reason: format!(
            "{status}: {}",
            String::from_utf8_lossy(&head).chars().take(300).collect::<String>().trim()
        ),
    })
}

/// Queues an alert without waiting, so that sign-in and housekeeping never
/// stall behind a slow channel.
pub fn send(app: &App, mut note: Note) {
    note.time = crate::clock::stamp();
    if let Err(mpsc::error::TrySendError::Full(note)) = app.notes.try_send(note) {
        warn!("notification queue is full; dropped {:?}", note.title);
    }
}

/// Delivers queued alerts one at a time, each channel retried independently.
///
/// At most once: an alert that exhausts its attempts is dropped, and the state
/// that produced it (`down_since`, the traffic step, the digest date) already
/// records it as sent, so it is not raised again.
pub async fn deliver(app: Shared, mut inbox: mpsc::Receiver<Note>) {
    while let Some(note) = inbox.recv().await {
        for channel in channels(&app, None) {
            for attempt in 1..=ATTEMPTS {
                match post(&app, &channel, &note).await {
                    Ok(()) => break,
                    Err(f) if !f.retry || attempt == ATTEMPTS => {
                        warn!("{} alert {:?} not delivered: {}", channel.name(), note.title, f.reason);
                        break;
                    }
                    Err(f) => {
                        debug!("{} alert {:?}, attempt {attempt}: {}", channel.name(), note.title, f.reason);
                        tokio::time::sleep(RETRY).await;
                    }
                }
            }
        }
    }
}

/// `GET /api/notify/presets`: what the panel's menu offers.
///
/// Its own route rather than a field on `/api/settings`: everything that route
/// returns is a setting the panel echoes back to the write side, and a list the
/// hub would have to accept back as a value is not one. Read-only, so it is
/// fetched once when the panel draws the card.
pub async fn presets(_: Admin) -> Json<Value> {
    Json(json!(PRESETS.iter().map(|(name, body)| json!({"name": name, "body": body})).collect::<Vec<_>>()))
}

/// The channel a test names, if it names one. Absent means every configured one.
#[derive(Deserialize)]
pub struct Which {
    channel: Option<String>,
}

/// `POST /api/notify/test[?channel=webhook]`: one alert through the channel
/// named, or through every configured one, past the queue and its retries, so
/// each channel's own error reaches the panel.
///
/// The panel always sends the channel: it asks from inside that channel's card,
/// and an operator tuning a Feishu card wants Feishu's answer, not Telegram's.
/// The unnamed form stays for a one-click check of the whole path.
///
/// The optional body is the card's own form, which is what lets the button work on
/// an unsaved channel: see [`Draft`]. No body means "send what is stored", which is
/// what the unnamed whole-path form and any caller from before the draft do.
pub async fn test(_: Admin, State(app): State<Shared>, Query(which): Query<Which>, body: Bytes) -> Response {
    let draft = if body.is_empty() {
        None
    } else {
        match serde_json::from_slice::<Draft>(&body) {
            Ok(draft) => Some(draft),
            Err(e) => return answer(StatusCode::BAD_REQUEST, format!("测试参数无法解析：{e}")),
        }
    };
    let wanted = which.channel.as_deref().map(str::to_ascii_lowercase);
    if let Some(name) = &wanted {
        if !matches!(name.as_str(), "telegram" | "webhook" | "smtp") {
            return answer(StatusCode::BAD_REQUEST, "没有这个通知渠道");
        }
    }
    let mut channels = channels(&app, draft.as_ref());
    if let Some(name) = &wanted {
        channels.retain(|c| c.name().eq_ignore_ascii_case(name));
    }
    if channels.is_empty() {
        // Named rather than "no channel configured": the operator is looking at
        // the card that has no URL in it yet.
        return answer(
            StatusCode::BAD_REQUEST,
            match wanted.as_deref() {
                Some("telegram") => "还没有配置 Telegram",
                Some("webhook") => "还没有配置 Webhook",
                Some(_) => "还没有配置 SMTP：服务器和至少一个收件人",
                None => "还没有配置通知渠道",
            },
        );
    }
    let note = Note {
        event: "test",
        title: "✅ 测试通知".into(),
        message: "收到这条说明通知渠道可用".into(),
        time: crate::clock::stamp(),
        ..Default::default()
    };
    let mut failed = Vec::new();
    for channel in &channels {
        if let Err(f) = post(&app, channel, &note).await {
            warn!("{} test alert not delivered: {}", channel.name(), f.reason);
            failed.push(format!("{}：{}", channel.name(), f.shown));
        }
    }
    if failed.is_empty() {
        Json(json!({"sent": channels.iter().map(Channel::name).collect::<Vec<_>>()})).into_response()
    } else {
        answer(StatusCode::BAD_GATEWAY, failed.join("；"))
    }
}

pub fn signed_in(app: &App, how: &str, ip: IpAddr) {
    if app.db.get("notify_login").as_deref() != Some("off") {
        let message = format!("{how} · 来自 {ip}");
        send(app, Note { event: "login", title: "🔑 面板登录".into(), message, ..Default::default() });
    }
}

/// Expiry dates that housekeeping rolled forward, as `(name, "old → new")`.
pub fn renewed(app: &App, items: Vec<(&str, String)>) {
    if number(app, "notify_expiry") > 0 {
        if let Some(note) = batch("renew", "🔁", "已自动续期", items) {
            send(app, note);
        }
    }
}

/// Once a day from 09:00 hub time, the nodes expiring within the configured
/// window. The date is stored once sent, so a restart does not repeat it, and
/// not while no channel is configured, so one configured later that day still
/// receives the digest.
pub fn expiry_digest(app: &App, now: ZonedDateTime) -> Result<Option<Note>> {
    let days = number(app, "notify_expiry");
    let today = now.date();
    if days == 0
        || now.hour() < 9
        || app.db.get("notify_expiry_sent") == Some(today.to_string())
        || channels(app, None).is_empty()
    {
        return Ok(None);
    }
    let mut soon: Vec<(Date, String)> = app
        .db
        .nodes()?
        .into_iter()
        .filter_map(|n| {
            let date = n.expires_at.as_deref()?.parse::<Date>().ok()?;
            (0..=days).contains(&crate::clock::days_between(today, date)).then_some((date, n.name))
        })
        .collect();
    soon.sort();
    app.db.set("notify_expiry_sent", &today.to_string())?;
    let items = soon
        .iter()
        .map(|(date, name)| {
            let left = match crate::clock::days_between(today, *date) {
                0 => "今天到期".into(),
                d => format!("还剩 {d} 天"),
            };
            (name.as_str(), format!("{date} {left}"))
        })
        .collect();
    Ok(batch("expiry", "⏳", "即将到期", items))
}

/// One alert for any number of nodes: a list in the message, the names in
/// `node`. `None` when there is nothing to say.
fn batch(event: &'static str, mark: &str, what: &str, items: Vec<(&str, String)>) -> Option<Note> {
    let (title, message) = match items.as_slice() {
        [] => return None,
        [(name, detail)] => (format!("{mark} {name} {what}"), detail.clone()),
        _ => {
            let mut lines: Vec<String> =
                items.iter().take(LISTED).map(|(name, detail)| format!("{name} · {detail}")).collect();
            if items.len() > LISTED {
                lines.push(format!("……另外 {} 台", items.len() - LISTED));
            }
            (format!("{mark} {} 台节点{what}", items.len()), lines.join("\n"))
        }
    };
    let node = items.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(", ");
    Some(Note { event, node, title, message, ..Default::default() })
}

/// Per node, the billing period and the traffic step last announced in it, as
/// JSON, so that a step crossed while the hub was stopped is announced on its
/// return and one announced before is not repeated. Read every sweep rather
/// than held in memory, so a restored database brings its own. Outside
/// `notify_`, whose keys the panel reads and writes.
const TRAFFIC_ALERTED: &str = "traffic_alerted";

/// Sweep state that need not outlive the process.
#[derive(Default)]
pub struct Watch {
    /// Per absent node, when a sweep first found it absent. Absence is measured
    /// from here rather than from `last_seen`, which an agent reporting every few
    /// minutes leaves minutes old: measured from that, a restart of such an agent
    /// caught by a single sweep would already be past the grace period. After a
    /// hub restart the first sweep finds every node absent, which also gives each
    /// agent the whole grace period to reconnect.
    absent: HashMap<i64, i64>,
    /// Per node, when it last returned from an absence longer than the grace
    /// period. Absences shorter than that, such as an agent restart, do not count.
    returned: HashMap<i64, i64>,
}

pub async fn watch(app: Shared) {
    let mut watch = Watch::default();
    let mut ticker = tokio::time::interval(SWEEP);
    loop {
        ticker.tick().await;
        // Synchronous database work, kept off the runtime threads like a report.
        match tokio::task::block_in_place(|| sweep(&app, &mut watch, crate::clock::stamp())) {
            Ok(notes) => notes.into_iter().for_each(|note| send(&app, note)),
            Err(e) => warn!("notification sweep failed: {e:#}"),
        }
    }
}

/// One pass over every node. Nodes going offline, nodes returning and traffic
/// crossings are each gathered into one alert per pass. An outage on the hub's
/// side, which drops every agent within about 30 s, therefore produces one or
/// two alerts rather than one per node (two for 40 nodes in simulation), and the
/// rate stays below the 20 messages a minute that Telegram groups, DingTalk and
/// WeCom accept.
///
/// A return is announced only after an offline alert, whether or not the node
/// still has alerts enabled: brief disconnections within the grace period stay
/// silent in both directions. Nothing is recorded as announced while no channel
/// is configured, so configuring one afterwards still reports nodes already down
/// and traffic already past a step.
fn sweep(app: &App, watch: &mut Watch, now: i64) -> Result<Vec<Note>> {
    let online: HashSet<i64> = app.agents.read().unwrap_or_else(|e| e.into_inner()).keys().copied().collect();
    let nodes = app.db.nodes()?;
    // A deleted node's id is never issued again (`db::next_id`); this only
    // keeps the maps from growing with deleted nodes.
    let ids: HashSet<i64> = nodes.iter().map(|n| n.id).collect();
    watch.absent.retain(|id, _| ids.contains(id));
    watch.returned.retain(|id, _| ids.contains(id));
    let grace = number(app, "notify_grace") * 60;
    let armed = !channels(app, None).is_empty();
    let (mut down, mut up) = (Vec::new(), Vec::new());
    for node in &nodes {
        if online.contains(&node.id) {
            if watch.absent.remove(&node.id).is_some_and(|since| now - since >= grace) {
                watch.returned.insert(node.id, now);
            }
            if node.down_since > 0 {
                app.db.set_down_since(node.id, 0)?;
                up.push((node.name.as_str(), format!("离线 {}", span(now - node.down_since))));
            }
            continue;
        }
        // A node that has never reported cannot be announced, and tracking its
        // absence would count its first connection as a return from an outage.
        if node.last_seen == 0 {
            continue;
        }
        let since = *watch.absent.entry(node.id).or_insert(now);
        let flapping = watch.returned.get(&node.id).is_some_and(|back| since - back < FLAP_WINDOW);
        let wait = if flapping { FLAP_GRACE } else { grace };
        if armed && node.notify && node.down_since == 0 && now - since >= wait {
            app.db.set_down_since(node.id, node.last_seen)?;
            down.push((node.name.as_str(), format!("最后上报 {}", clock(node.last_seen))));
        }
    }
    let mut notes: Vec<Note> = [batch("offline", "🔴", "离线", down), batch("online", "🟢", "恢复在线", up)]
        .into_iter()
        .flatten()
        .collect();

    let percent = number(app, "notify_traffic");
    let mut metered = Vec::new();
    let traffic = if percent > 0 && armed { app.db.all_traffic() } else { HashMap::new() };
    // A failed read skips the section: taken for "nothing stored", it would
    // record this sweep's crossings without announcing them.
    let stored = match app.db.lookup(TRAFFIC_ALERTED) {
        Ok(stored) => stored,
        Err(e) => {
            warn!("reading the traffic steps announced failed: {e:#}");
            return Ok(notes);
        }
    };
    // None when nothing was stored: a hub upgraded from a release that kept the
    // steps in memory, or a database restored from one, records the steps
    // already reached rather than announcing every one again. Ordered, so that
    // unchanged state serializes to unchanged text.
    let alerted: Option<BTreeMap<i64, (String, i64)>> =
        stored.as_deref().and_then(|s| serde_json::from_str(s).ok());
    let primed = alerted.is_some();
    let mut alerted = alerted.unwrap_or_default();
    alerted.retain(|id, _| ids.contains(id));
    for node in nodes.iter().filter(|n| n.traffic_limit > 0) {
        let Some(t) = traffic.get(&node.id) else { continue };
        let used = t.month_used(&node.traffic_mode);
        // i128: 100 × a limit near i64::MAX would overflow.
        let reached = |p: i64| used as i128 * 100 >= node.traffic_limit as i128 * p as i128;
        let step = if reached(100) {
            100
        } else if reached(percent) {
            percent
        } else {
            0
        };
        // A step below the one recorded is a manual correction; storing it lets the
        // same crossing be announced again.
        let last = alerted.insert(node.id, (t.month_start.clone(), step));
        let told = last.is_some_and(|(period, last)| period == t.month_start && last >= step);
        if step == 0 || told || !primed {
            continue;
        }
        let mode = match node.traffic_mode.as_str() {
            "up" => "仅上行",
            "down" => "仅下行",
            "max" => "取较大值",
            _ => "上下行相加",
        };
        let share = used as i128 * 100 / node.traffic_limit as i128;
        let detail = format!(
            "已用 {share}%，{} / {}（{mode}），本期自 {} 起",
            gib(used),
            gib(node.traffic_limit),
            t.month_start
        );
        metered.push((node.name.as_str(), detail));
    }
    // Announced only once recorded: unrecorded, the next sweep would announce
    // the same step again, every 30 seconds while writes fail.
    let state = serde_json::to_string(&alerted)?;
    if stored.as_ref() != Some(&state) {
        if let Err(e) = app.db.set(TRAFFIC_ALERTED, &state) {
            warn!("saving the traffic steps announced failed: {e:#}");
            return Ok(notes);
        }
    }
    notes.extend(batch("traffic", "⚠️", "流量提醒", metered));
    Ok(notes)
}

fn span(seconds: i64) -> String {
    let minutes = seconds.max(0) / 60;
    match (minutes / 1_440, minutes / 60 % 24, minutes % 60) {
        (0, 0, m) => format!("{m} 分钟"),
        (0, h, m) => format!("{h} 小时 {m} 分钟"),
        (d, h, _) => format!("{d} 天 {h} 小时"),
    }
}

fn site_name(app: &App) -> String {
    setting(app, "site_name").unwrap_or_else(|| "Monitor".into())
}

/// Hub-local time with its offset: a hub in a container commonly runs on UTC
/// while its operator reads local time.
fn clock(ts: i64) -> String {
    crate::clock::at(ts).map(|t| t.strftime("%m-%d %H:%M %:z").to_string()).unwrap_or_default()
}

/// GiB, labelled GB as in the panel.
fn gib(bytes: i64) -> String {
    format!("{:.2} GB", bytes as f64 / (1u64 << 30) as f64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_ws::Agent;
    use crate::db::{Db, Node, NodePatch, TrafficPatch};

    fn app() -> App {
        App::for_test(Db::open(":memory:").unwrap())
    }

    fn node(app: &App, name: &str, notify: bool, last_seen: i64) -> i64 {
        let id = app
            .db
            .create_node(&Node { name: name.into(), traffic_reset_day: 1, ..Default::default() }, name)
            .unwrap();
        app.db.update_node(id, &NodePatch { notify: Some(notify), ..Default::default() }).unwrap();
        app.db.touch_seen(id, last_seen, &serde_json::Value::Null).unwrap();
        id
    }

    fn connect(app: &App, id: i64) {
        let (tx, _) = mpsc::channel(1);
        app.agents.write().unwrap().insert(id, Agent::new(1, tx));
    }

    /// Offline alerts are only marked while a channel exists to carry them.
    fn with_channel(app: &App) {
        app.db.set("notify_webhook_url", "http://127.0.0.1:9/").unwrap();
    }

    fn draft(json: Value) -> Draft {
        serde_json::from_value(json).expect("a form the panel could send")
    }

    /// The mail channel, as the card holds it: a host and one recipient are what
    /// make it exist, the port follows the protection when it was left empty, the
    /// sender falls back to the authenticated account, and none of it needs a
    /// password (a relay on the hub's own network takes none).
    #[test]
    fn a_mail_channel_needs_a_host_and_a_recipient_and_fills_in_the_rest() {
        let app = app();
        assert!(channels(&app, None).is_empty(), "nothing stored, nothing to send");

        // A host with no recipient is not a channel: there is nowhere to send.
        app.db.set("notify_smtp_host", "mail.example.com").unwrap();
        assert!(channels(&app, None).is_empty(), "no recipient yet");

        app.db.set("notify_smtp_to", "ops@example.com, dev@example.com").unwrap();
        let only = channels(&app, None);
        assert_eq!(only.len(), 1);
        match &only[0] {
            Channel::Email { server, from, to, subject, text } => {
                assert_eq!(server.host, "mail.example.com");
                assert_eq!(server.port, 465, "implicit TLS is what an empty row means");
                assert_eq!(server.security, crate::smtp::Security::Tls);
                assert!(server.user.is_empty() && server.password.is_empty(), "a relay may want no account");
                assert_eq!(to, &vec!["ops@example.com".to_owned(), "dev@example.com".to_owned()]);
                assert_eq!(from, "", "nothing to fall back to either: the envelope says so");
                assert_eq!(subject, DEFAULT_MAIL_SUBJECT);
                assert_eq!(text, DEFAULT_MAIL_TEXT);
            }
            other => unreachable!(
                "a mail form is {}, not {}",
                Channel::Email {
                    server: crate::smtp::Server {
                        host: String::new(),
                        port: 0,
                        security: crate::smtp::Security::Plain,
                        user: String::new(),
                        password: String::new(),
                    },
                    from: String::new(),
                    to: Vec::new(),
                    subject: String::new(),
                    text: String::new(),
                }
                .name(),
                other.name()
            ),
        }

        // A sender left blank is the account, which is what most relays require;
        // and the port follows the protection chosen rather than the one stored.
        app.db.set("notify_smtp_user", "probe@example.com").unwrap();
        app.db.set("notify_smtp_security", "starttls").unwrap();
        app.db.set("notify_smtp_port", "").unwrap();
        match &channels(&app, None)[0] {
            Channel::Email { server, from, .. } => {
                assert_eq!(from, "probe@example.com", "the account names the sender");
                assert_eq!(server.port, 587, "STARTTLS is 587 by convention");
                assert_eq!(server.security, crate::smtp::Security::StartTls);
            }
            other => unreachable!("still mail, not {}", other.name()),
        }

        // An explicit port wins, even where it disagrees with the convention: a
        // relay on a non-standard port is a real deployment.
        app.db.set("notify_smtp_port", "2525").unwrap();
        match &channels(&app, None)[0] {
            Channel::Email { server, .. } => assert_eq!(server.port, 2525),
            other => unreachable!("still mail, not {}", other.name()),
        }
    }

    /// The card can be tried before it is saved, like the others: the form's host,
    /// recipient, protection and password are the ones used, and the stored
    /// password stands in where the form left the field blank.
    #[test]
    fn a_mail_test_sends_the_unsaved_form_and_keeps_the_stored_password() {
        let app = app();
        app.db.set("notify_smtp_password", "stored").unwrap();

        let typed = draft(json!({
            "notify_smtp_host": "mail.example.com",
            "notify_smtp_to": "ops@example.com",
            "notify_smtp_security": "none",
            "notify_smtp_user": "probe",
            "notify_smtp_password": "",
            "notify_smtp_subject": "",
        }));
        match &channels(&app, Some(&typed))[0] {
            Channel::Email { server, subject, .. } => {
                assert_eq!(server.security, crate::smtp::Security::Plain);
                assert_eq!(server.port, 25, "the protection's own port, not the stored 465");
                assert_eq!(server.password, "stored", "a blank secret means the stored one");
                assert_eq!(subject, DEFAULT_MAIL_SUBJECT, "a blank template means the default");
            }
            other => unreachable!("a mail form is mail, not {}", other.name()),
        }
        assert!(channels(&app, None).is_empty(), "and none of that reached the settings");
    }

    /// What the card may store: a host without a scheme or port, a port in range,
    /// one of the three protections, plausible mailboxes on both ends, and a relay
    /// that takes no credentials at all.
    #[test]
    fn a_mail_setting_is_held_to_what_the_dialogue_can_carry() {
        assert_eq!(setting_error("notify_smtp_host", "mail.example.com"), None);
        assert_eq!(setting_error("notify_smtp_host", "127.0.0.1"), None);
        assert!(setting_error("notify_smtp_host", "smtp://mail.example.com").is_some(), "no scheme");
        assert!(
            setting_error("notify_smtp_host", "mail.example.com:587").is_some(),
            "the port is its own field"
        );
        assert!(
            setting_error("notify_smtp_host", "user@mail.example.com").is_some(),
            "a name, not an address"
        );
        assert_eq!(setting_error("notify_smtp_host", ""), None, "clearing the channel");

        assert_eq!(setting_error("notify_smtp_port", "587"), None);
        assert_eq!(setting_error("notify_smtp_port", ""), None, "empty means the default");
        assert!(setting_error("notify_smtp_port", "0").is_some());
        assert!(setting_error("notify_smtp_port", "70000").is_some());
        assert!(setting_error("notify_smtp_port", "五八七").is_some());

        assert_eq!(setting_error("notify_smtp_security", "tls"), None);
        assert_eq!(setting_error("notify_smtp_security", "starttls"), None);
        assert_eq!(setting_error("notify_smtp_security", "none"), None);
        assert_eq!(setting_error("notify_smtp_security", ""), None, "empty means the default");
        assert!(setting_error("notify_smtp_security", "ssl").is_some(), "465 is called tls here");

        // An account and its password are the relay's business: no shape is refused.
        assert_eq!(setting_error("notify_smtp_user", "probe"), None);
        assert_eq!(setting_error("notify_smtp_user", "probe@example.com"), None);
        assert_eq!(setting_error("notify_smtp_user", ""), None);
        assert_eq!(
            setting_error("notify_smtp_password", "abcd efgh ijkl"),
            None,
            "authorization codes have spaces"
        );
        assert_eq!(setting_error("notify_smtp_password", ""), None);

        assert_eq!(setting_error("notify_smtp_from", "probe@example.com"), None);
        assert_eq!(setting_error("notify_smtp_from", "探针 <probe@example.com>"), None);
        assert_eq!(setting_error("notify_smtp_from", ""), None, "empty means the account");
        assert!(setting_error("notify_smtp_from", "probe").is_some(), "no @");
        assert!(setting_error("notify_smtp_from", "probe@").is_some());
        assert!(setting_error("notify_smtp_from", "a@b c@d").is_some(), "one address only");

        assert_eq!(setting_error("notify_smtp_to", "ops@example.com"), None);
        assert_eq!(setting_error("notify_smtp_to", "ops@example.com, dev@example.com"), None);
        assert_eq!(setting_error("notify_smtp_to", "ops@example.com\ndev@example.com"), None);
        assert!(setting_error("notify_smtp_to", "ops@example.com, oops").is_some(), "names the bad one");
        let many = (1..=MAIL_RECIPIENTS + 1).map(|n| format!("a{n}@example.com")).collect::<Vec<_>>();
        assert!(setting_error("notify_smtp_to", &many.join(",")).is_some(), "a card is not a mailing list");
    }

    /// The password is a secret like the others: reported as set or not, never
    /// sent back.
    #[test]
    fn the_mail_password_is_never_read_back() {
        use serde_json::Map;
        let app = app();
        let mut out = Map::new();
        settings(&app, &mut out);
        assert_eq!(out["notify_smtp_password_set"], false);
        assert_eq!(out["notify_smtp_security"], "tls", "the default, so a save echoes something valid");
        assert_eq!(out["notify_smtp_port"], "465");

        app.db.set("notify_smtp_password", "s3cret").unwrap();
        let mut out = Map::new();
        settings(&app, &mut out);
        assert_eq!(out["notify_smtp_password_set"], true);
        assert!(!out.contains_key("notify_smtp_password"), "only the flag: {out:?}");
    }

    /// The test button sends the card's own form, so a channel can be tried before
    /// it is saved -- and a secret the panel did not retype is the one the hub
    /// already holds, since it never sends a stored one back.
    #[test]
    fn a_test_sends_the_form_before_it_is_saved() {
        let app = app();
        assert!(channels(&app, None).is_empty(), "nothing stored, nothing to send");

        let typed = draft(json!({
            "notify_telegram_token": "1:AA-b_c",
            "notify_telegram_chat": "-1001234",
            "notify_telegram_text": "",
        }));
        let only = channels(&app, Some(&typed));
        assert_eq!(only.len(), 1, "a channel that was never saved can still be tested");
        match &only[0] {
            Channel::Telegram { token, chat, text } => {
                assert_eq!((token.as_str(), chat.as_str()), ("1:AA-b_c", "-1001234"));
                assert_eq!(text, DEFAULT_TEXT, "an empty template means the default one");
            }
            other => unreachable!("a Telegram form is Telegram, not {}", other.name()),
        }

        // Stored and then edited: what the form echoes wins, the blank secret keeps
        // the stored one, and the whole channel is one the settings never held.
        app.db.set("notify_telegram_token", "9:ZZ").unwrap();
        app.db.set("notify_telegram_chat", "-1009").unwrap();
        let edited = draft(json!({
            "notify_telegram_token": "",
            "notify_telegram_chat": "-1001",
            "notify_telegram_text": "typed",
        }));
        match &channels(&app, Some(&edited))[0] {
            Channel::Telegram { token, chat, text } => {
                assert_eq!(token, "9:ZZ", "the stored token carries over");
                assert_eq!(chat, "-1001", "the edited chat does not");
                assert_eq!(text, "typed");
            }
            other => unreachable!("a Telegram form is Telegram, not {}", other.name()),
        }
        assert_eq!(channels(&app, None).len(), 1, "and none of that was written to the settings");

        // A webhook needs only its URL, and clearing the chat in the form leaves no
        // Telegram channel at all rather than testing the one that was stored.
        let hook = draft(json!({
            "notify_telegram_chat": "",
            "notify_webhook_url": "http://127.0.0.1:9/",
            "notify_webhook_body": "",
        }));
        let both = channels(&app, Some(&hook));
        assert_eq!(both.len(), 1, "the emptied chat loses Telegram, the typed URL adds Webhook");
        assert_eq!(both[0].name(), "Webhook");
    }

    #[test]
    fn a_rendered_body_stays_json_whatever_the_values_contain() {
        let body = render(
            r#"{"t":"{{title}}","m":"{{message}}","n":"{{node}}","s":"{{site}}","x":"{{other}}"}"#,
            &sample(),
            r#"my "hub""#,
            true,
        );
        let parsed: Value = serde_json::from_str(&body).unwrap();
        // Single pass: the title's own "{{message}}" is text, not a placeholder.
        assert_eq!(parsed["t"], "{{message}}");
        assert_eq!(parsed["m"], "line\nline");
        assert_eq!(parsed["n"], r#"a"b\c"#);
        assert_eq!(parsed["s"], r#"my "hub""#);
        assert_eq!(parsed["x"], "{{other}}", "an unknown placeholder is left as written");
        // Telegram's text is not JSON: the same values arrive unescaped.
        assert_eq!(
            render("[{{site}}] {{node}}\n{{message}}", &sample(), "hub", false),
            "[hub] a\"b\\c\nline\nline"
        );

        assert_eq!(setting_error("notify_webhook_body", DEFAULT_BODY), None);
        assert!(setting_error("notify_webhook_body", r#"{"content": {{title}}}"#).is_some(), "unquoted");
        assert!(setting_error("notify_webhook_headers", "Authorization Bearer x").is_some());
        assert_eq!(setting_error("notify_webhook_headers", "Authorization: Bearer x\n\nX-Id: 1"), None);
        assert!(setting_error("notify_telegram_token", "123:abc/../x").is_some(), "goes into the path");
        assert_eq!(setting_error("notify_telegram_token", "123456:AA-b_c"), None);
        for chat in ["-1001234", "42", "@my_channel", ""] {
            assert_eq!(setting_error("notify_telegram_chat", chat), None, "{chat}");
        }
        assert!(setting_error("notify_telegram_chat", "-").is_some());
        assert!(
            setting_error("notify_expiry_sent", "2026-01-01").is_some(),
            "internal state is not a setting"
        );
        assert!(setting_error("notify_unknown", "").is_some(), "an empty value does not make a key known");

        // A long list is cut to what Discord and WeCom accept; `node` stays whole.
        let names: Vec<String> = (0..60).map(|i| format!("n{i}")).collect();
        let note =
            batch("offline", "🔴", "离线", names.iter().map(|n| (n.as_str(), "d".into())).collect()).unwrap();
        assert_eq!(note.title, "🔴 60 台节点离线");
        assert_eq!(note.message.lines().count(), LISTED + 1);
        assert!(note.message.ends_with("……另外 40 台"));
        assert_eq!(note.node.split(", ").count(), 60);
    }

    /// The preset a menu names, for the tests that care about one of them.
    fn preset(name: &str) -> &'static str {
        PRESETS.iter().find(|(n, _)| n.contains(name)).expect("a preset by that name").1
    }

    /// A node name carrying the characters a hand-written JSON breaks on, and a
    /// message of the shape `batch` sends for several nodes.
    fn hostile() -> Note {
        Note {
            event: "offline",
            node: r#"a"b\c"#.into(),
            title: r#"🔴 a"b\c 离线"#.into(),
            message: "最后上报 09-15 20:13 +08:00\n……另外 2 台".into(),
            time: 0,
        }
    }

    /// Every body the menu offers has to survive the renderer: valid JSON with
    /// the placeholders filled, and the substituted values escaped as text. A
    /// preset is written once and clicked by operators who have no way to debug
    /// it, so the check belongs here rather than in a group chat.
    ///
    /// That a placeholder outside its quotes is refused -- which is what makes
    /// this parsing worth doing -- is held by
    /// `a_rendered_body_stays_json_whatever_the_values_contain`.
    #[test]
    fn every_preset_renders_as_the_json_it_describes() {
        for (name, body) in PRESETS {
            assert_eq!(setting_error("notify_webhook_body", body), None, "{name}");
            let rendered = render(body, &hostile(), "Monitor", true);
            let parsed: Value =
                serde_json::from_str(&rendered).unwrap_or_else(|e| panic!("{name}: {e}\n{rendered}"));
            // Every preset carries the title, and the title is where the quote
            // and the backslash land: escaped once, it stays one JSON string.
            assert!(parsed.to_string().contains(r#"a\"b\\c"#), "{name}: {rendered}");
        }
    }

    /// The card is the one preset whose shape Feishu checks rather than reads, so
    /// it is held to the envelope its documentation gives: `msg_type`, a header
    /// title, one lark_md body, and a footer naming the hub.
    #[test]
    fn the_feishu_card_keeps_the_envelope_feishu_reads() {
        let note = hostile();
        let rendered = render(preset("飞书 卡片"), &note, "Monitor", true);
        let parsed: Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(parsed["msg_type"], "interactive");
        let card = &parsed["card"];
        assert_eq!(card["header"]["title"]["content"], note.title, "the coloured header is the alert");
        assert_eq!(card["elements"][0]["text"]["content"], note.message, "newlines survive as text");
        let footer = card["elements"][2]["elements"][0]["content"].as_str().unwrap();
        assert_eq!(footer, format!("Monitor · {}", clock(note.time)), "{footer}");
    }

    /// The panel asks from inside a channel's own card, so an unconfigured
    /// channel has to be named: "no channel configured" is written for a page
    /// with two empty cards on it, where the reader already knows that.
    #[tokio::test]
    async fn a_test_that_names_a_channel_answers_for_that_channel() {
        let app = std::sync::Arc::new(app());
        let ask = |channel: Option<&str>, form: &str| {
            let app = app.clone();
            let which = Which { channel: channel.map(str::to_owned) };
            let body = Bytes::from(form.to_owned());
            async move {
                let response = test(Admin, State(app), Query(which), body).await;
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
                (status, String::from_utf8(body.to_vec()).unwrap())
            }
        };

        for (channel, named) in [(Some("telegram"), "Telegram"), (Some("webhook"), "Webhook")] {
            let (status, body) = ask(channel, "").await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{channel:?}");
            assert!(body.contains(named), "{channel:?}: {body}");
        }
        // Nothing configured at all, and a name no channel answers to.
        assert!(ask(None, "").await.1.contains("还没有配置通知渠道"));
        assert_eq!(ask(Some("discord"), "").await.0, StatusCode::BAD_REQUEST);
        assert!(ask(Some("discord"), "").await.1.contains("没有这个通知渠道"));
        // The form the button carries: an incomplete one is refused with the same
        // words, and a body that is not a form at all says so rather than 500.
        let half = r#"{"notify_telegram_token": "1:AA-b_c"}"#;
        assert!(ask(Some("telegram"), half).await.1.contains("还没有配置 Telegram"));
        assert_eq!(ask(Some("webhook"), "not json").await.0, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn offline_is_announced_once_after_the_grace_period_and_paired_with_the_return() {
        let app = app();
        let now = 1_000_000;
        let a = node(&app, "a", true, now - 600);
        node(&app, "b", true, now - 600);
        let quiet = node(&app, "quiet", false, now - 600);
        let brief = node(&app, "brief", true, now - 600);
        let mut watch = Watch::default();

        // Nothing is marked while no channel could carry the alert, so the nodes
        // are still reported once one is configured.
        assert!(sweep(&app, &mut watch, now).unwrap().is_empty(), "the grace period starts when seen absent");
        assert!(sweep(&app, &mut watch, now + 180).unwrap().is_empty(), "no channel");
        with_channel(&app);
        connect(&app, brief);
        let notes = sweep(&app, &mut watch, now + 210).unwrap();
        assert_eq!(notes.len(), 1, "two nodes down in one sweep are one alert");
        assert_eq!(notes[0].title, "🔴 2 台节点离线");
        assert_eq!(notes[0].node, "a, b", "not the opted-out node, nor one back within the grace period");
        assert!(sweep(&app, &mut watch, now + 240).unwrap().is_empty(), "announced once");

        // A restart forgets nothing that was announced: the state is in the row.
        let mut restarted = Watch::default();
        assert!(sweep(&app, &mut restarted, now + 300).unwrap().is_empty());
        assert!(sweep(&app, &mut restarted, now + 900).unwrap().is_empty());

        connect(&app, a);
        connect(&app, quiet);
        let notes = sweep(&app, &mut restarted, now + 900).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].event, "online");
        assert_eq!(notes[0].title, "🟢 a 恢复在线", "only the node whose absence was announced");
        assert_eq!(notes[0].message, "离线 25 分钟");
        assert!(sweep(&app, &mut restarted, now + 930).unwrap().is_empty());
    }

    #[test]
    fn a_webhook_url_is_http_or_https() {
        assert_eq!(setting_error("notify_webhook_url", "https://example.com/hook"), None);
        assert_eq!(setting_error("notify_webhook_url", "http://10.0.0.2:8080/"), None, "a relay nearby");
        assert!(setting_error("notify_webhook_url", "ftp://example.com/").is_some());
        assert!(setting_error("notify_webhook_url", "example.com/hook").is_some());
    }

    #[test]
    fn an_absence_within_the_grace_period_is_not_an_outage() {
        let app = app();
        with_channel(&app);
        let now = 1_000_000;
        node(&app, "n", true, now - 600);
        let mut watch = Watch::default();
        assert!(sweep(&app, &mut watch, now).unwrap().is_empty(), "the grace period starts when seen absent");
        assert!(sweep(&app, &mut watch, now + 150).unwrap().is_empty(), "inside the default three minutes");
        assert_eq!(sweep(&app, &mut watch, now + 210).unwrap().len(), 1);
    }

    /// `last_seen` is written once a minute at best, and once per report for an
    /// agent reporting less often. Measured from it, a restart of an agent on a
    /// five-minute interval would be past the grace period the moment a sweep
    /// caught it.
    #[test]
    fn a_restart_is_not_an_outage_however_old_the_last_report_is() {
        let app = app();
        with_channel(&app);
        let now = 1_000_000;
        let id = node(&app, "slow", true, now - 240);
        connect(&app, id);
        let mut watch = Watch::default();
        assert!(sweep(&app, &mut watch, now).unwrap().is_empty());
        app.agents.write().unwrap().remove(&id);
        assert!(sweep(&app, &mut watch, now + 30).unwrap().is_empty(), "absent for one sweep");
        connect(&app, id);
        assert!(sweep(&app, &mut watch, now + 60).unwrap().is_empty());
    }

    #[test]
    fn a_flapping_node_is_reported_only_once_an_absence_outlasts_half_an_hour() {
        let app = app();
        let t = 1_000_000;
        with_channel(&app);
        let id = node(&app, "flappy", true, t);
        let mut watch = Watch::default();
        let mut at = |now: i64| -> Vec<&'static str> {
            sweep(&app, &mut watch, now).unwrap().into_iter().map(|n| n.event).collect()
        };
        let back = |now| {
            connect(&app, id);
            app.db.touch_seen(id, now, &serde_json::Value::Null).unwrap();
        };
        let gone = |last_seen| {
            app.agents.write().unwrap().remove(&id);
            app.db.touch_seen(id, last_seen, &serde_json::Value::Null).unwrap();
        };

        // A five-minute absence is an ordinary outage.
        assert!(at(t).is_empty());
        assert_eq!(at(t + 300), ["offline"]);
        back(t + 330);
        assert_eq!(at(t + 330), ["online"]);
        // Gone again ten minutes later: flapping, so ten minutes pass in silence,
        // but an absence that reaches half an hour is still reported.
        gone(t + 900);
        assert!(at(t + 900).is_empty());
        assert!(at(t + 1_500).is_empty());
        assert_eq!(at(t + 2_700), ["offline"]);
        back(t + 2_730);
        assert_eq!(at(t + 2_730), ["online"]);

        // An hour online restores the ordinary grace period.
        gone(t + 2_730 + 3_600);
        assert!(at(t + 2_730 + 3_600).is_empty());
        assert_eq!(at(t + 2_730 + 3_600 + 180), ["offline"]);
        back(t + 6_600);
        at(t + 6_600);

        // A 30-second absence, an agent restart, is not a flap.
        gone(t + 10_800);
        at(t + 10_830);
        back(t + 10_860);
        at(t + 10_860);
        gone(t + 11_000);
        assert!(at(t + 11_000).is_empty());
        assert_eq!(at(t + 11_180), ["offline"], "the next absence keeps the ordinary grace period");
    }

    /// A node created after a delete gets a fresh id, and a node's first
    /// connection is not a return from an outage: either would put a new node on
    /// the flapping grace period or suppress its first traffic alert.
    #[test]
    fn a_new_node_starts_with_no_absence_return_or_traffic_step() {
        let app = app();
        with_channel(&app);
        let (t, gb) = (1_000_000, 1i64 << 30);
        let metered = |id: i64| {
            app.db
                .update_node(id, &NodePatch { traffic_limit: Some(100 * gb), ..Default::default() })
                .unwrap();
            let patch = TrafficPatch { month_rx: Some(90 * gb), month_tx: Some(0), ..Default::default() };
            app.db.set_traffic(id, &patch).unwrap();
        };
        // Primed, as on a hub that has stored steps before.
        app.db.set(TRAFFIC_ALERTED, "{}").unwrap();
        let mut watch = Watch::default();
        let mut at = |now: i64| -> Vec<&'static str> {
            sweep(&app, &mut watch, now).unwrap().into_iter().map(|n| n.event).collect()
        };

        let old = node(&app, "old", false, t);
        metered(old);
        assert_eq!(at(t), ["traffic"]);
        app.db.delete_node(old).unwrap();
        assert!(at(t + 30).is_empty());

        let new = node(&app, "new", true, 0);
        assert_ne!(new, old, "a deleted node's id is not issued again");
        metered(new);
        assert_eq!(at(t + 60), ["traffic"]);
        connect(&app, new);
        app.db.touch_seen(new, t + 600, &serde_json::Value::Null).unwrap();
        assert!(at(t + 600).is_empty());
        app.agents.write().unwrap().remove(&new);
        assert!(at(t + 630).is_empty());
        assert_eq!(at(t + 810), ["offline"], "the ordinary grace period");
    }

    #[test]
    fn traffic_is_announced_at_the_threshold_and_at_the_allowance_once_each() {
        let app = app();
        let id = node(&app, "t", false, 0);
        let gb = 1i64 << 30;
        app.db.update_node(id, &NodePatch { traffic_limit: Some(100 * gb), ..Default::default() }).unwrap();
        let mut watch = Watch::default();
        let used = |month_rx: i64| {
            app.db.set_traffic(
                id,
                &TrafficPatch { month_rx: Some(month_rx), month_tx: Some(0), ..Default::default() },
            )
        };
        let titles = |watch: &mut Watch| -> Vec<String> {
            let notes = sweep(&app, watch, 0).unwrap().into_iter().filter(|n| n.event == "traffic");
            notes.map(|n| format!("{} {}", n.title, n.message.split('，').next().unwrap())).collect()
        };

        used(85 * gb).unwrap();
        assert!(titles(&mut watch).is_empty());
        assert!(titles(&mut watch).is_empty(), "no channel");
        with_channel(&app);
        assert_eq!(
            titles(&mut watch),
            ["⚠️ t 流量提醒 已用 85%"],
            "a crossing made before the channel existed"
        );
        let mut watch = Watch::default();
        assert!(titles(&mut watch).is_empty(), "a restart does not repeat a step announced before it");
        used(10 * gb).unwrap();
        assert!(titles(&mut watch).is_empty(), "below the threshold");
        used(81 * gb).unwrap();
        assert_eq!(
            titles(&mut watch),
            ["⚠️ t 流量提醒 已用 81%"],
            "a correction downward re-arms the crossing"
        );
        used(95 * gb).unwrap();
        assert!(titles(&mut watch).is_empty(), "no alert per percent between the two steps");
        used(100 * gb).unwrap();
        assert_eq!(titles(&mut watch), ["⚠️ t 流量提醒 已用 100%"]);
        assert!(titles(&mut watch).is_empty());

        app.db.set("notify_traffic", "0").unwrap();
        used(10 * gb).unwrap();
        titles(&mut watch);
        used(100 * gb).unwrap();
        assert!(titles(&mut watch).is_empty(), "0 turns the reminder off");
    }

    #[test]
    fn steps_crossed_while_the_hub_was_stopped_are_announced_on_its_return() {
        let app = app();
        with_channel(&app);
        let id = node(&app, "t", false, 0);
        let gb = 1i64 << 30;
        app.db.update_node(id, &NodePatch { traffic_limit: Some(100 * gb), ..Default::default() }).unwrap();
        let used = |month_rx: i64| {
            let patch = TrafficPatch { month_rx: Some(month_rx), month_tx: Some(0), ..Default::default() };
            app.db.set_traffic(id, &patch).unwrap();
        };
        let shares = |watch: &mut Watch| -> Vec<String> {
            let notes = sweep(&app, watch, 0).unwrap().into_iter().filter(|n| n.event == "traffic");
            notes.map(|n| n.message.split('，').next().unwrap().to_owned()).collect()
        };

        // Upgraded from a release that stored nothing: recorded, not announced.
        used(85 * gb);
        assert!(shares(&mut Watch::default()).is_empty());
        // 80 % recorded before the restart, 100 % reached after it.
        used(100 * gb);
        assert_eq!(shares(&mut Watch::default()), ["已用 100%"]);
        assert!(shares(&mut Watch::default()).is_empty(), "announced once");
        // 70 % when stopped, 100 % on return.
        used(70 * gb);
        shares(&mut Watch::default());
        used(100 * gb);
        assert_eq!(shares(&mut Watch::default()), ["已用 100%"]);
        // A restored database brings its own steps to the running sweep.
        let mut watch = Watch::default();
        app.db.set(TRAFFIC_ALERTED, "{}").unwrap();
        assert_eq!(shares(&mut watch), ["已用 100%"]);
    }

    #[test]
    fn the_expiry_digest_is_sent_once_a_day_from_nine() {
        let app = app();
        let at = |h| {
            crate::clock::zone()
                .to_zoned_datetime(jiff::civil::DateTime::new(2026, 9, 15, h, 0, 0, 0).unwrap())
                .unwrap()
        };
        for (name, date) in
            [("later", "2026-09-30"), ("soon", "2026-09-20"), ("today", "2026-09-15"), ("gone", "2026-09-14")]
        {
            let id = node(&app, name, false, 0);
            app.db.set_expiry(id, date).unwrap();
        }
        assert!(expiry_digest(&app, at(9)).unwrap().is_none(), "no channel, and the day is not spent");
        with_channel(&app);
        assert!(expiry_digest(&app, at(8)).unwrap().is_none(), "not before nine");
        let note = expiry_digest(&app, at(9)).unwrap().unwrap();
        assert_eq!(note.title, "⏳ 2 台节点即将到期");
        assert_eq!(note.message, "today · 2026-09-15 今天到期\nsoon · 2026-09-20 还剩 5 天");
        assert!(expiry_digest(&app, at(10)).unwrap().is_none(), "once per day");
    }
}
