//! Turns Slack's markup and message objects into plain text, and back.
use serde_json::Value;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct File {
    pub id: String,
    pub name: String,
    pub mime: String,
    pub size: u64,
    pub url: String,
}

#[derive(Clone, Debug, Default)]
pub struct Message {
    pub chat: String,
    /// Slack's `ts`, which is both its time and its name
    pub id: String,
    /// The first message of the thread it is in. Empty outside of one, and for
    /// the first message itself.
    pub thread: String,
    pub user: String,
    /// What it calls itself, for apps and people from elsewhere
    pub name: String,
    /// In Slack's markup
    pub text: String,
    pub files: Vec<File>,
    pub edited: bool,
    pub replies: u64,
    pub reactions: Vec<String>,
    /// Who started the thread it is in
    pub answers: String,
}

impl Message {
    pub fn at(&self) -> i64 {
        seconds(&self.id)
    }
    /// How agents name it. Slack finds an answer only by way of its thread.
    pub fn reference(&self) -> String {
        if self.thread.is_empty() { self.id.clone() } else { format!("{}@{}", self.id, self.thread) }
    }
    pub fn mentions(&self, user: &str) -> bool {
        self.text.contains(&format!("<@{user}>")) || self.text.contains(&format!("<@{user}|")) || ["<!channel", "<!here", "<!everyone"].iter().any(|m| self.text.contains(m))
    }
}

pub fn seconds(ts: &str) -> i64 {
    ts.split('.').next().and_then(|s| s.parse().ok()).unwrap_or(0)
}

pub fn is_ts(ts: &str) -> bool {
    ts.split_once('.').is_some_and(|(a, b)| a.len() >= 9 && !b.is_empty() && a.len() + b.len() < 24 && (a.to_owned() + b).bytes().all(|c| c.is_ascii_digit()))
}

/// Channels start with C, G or D and people with U or W.
pub fn is_id(id: &str, kinds: &str) -> bool {
    id.len() >= 3 && id.starts_with(|c| kinds.contains(c)) && id.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

pub fn cut(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_string(),
    }
}

/// A message from the API or an event. None for joins, topics and other notes
/// Slack writes itself.
pub fn message(v: &Value, chat: &str) -> Option<Message> {
    let s = |v: &Value| v.as_str().unwrap_or_default().to_string();
    const SAID: [&str; 6] = ["", "bot_message", "file_share", "thread_broadcast", "me_message", "reply_broadcast"];
    if !SAID.contains(&v["subtype"].as_str().unwrap_or_default()) || !is_ts(v["ts"].as_str()?) {
        return None;
    }
    let id = s(&v["ts"]);
    // Search only tells the thread in the message's link.
    let thread = v["thread_ts"].as_str().or_else(|| v["permalink"].as_str()?.split_once("thread_ts=")?.1.split('&').next()).filter(|t| *t != id && is_ts(t));
    let mut text = s(&v["text"]);
    if text.trim().is_empty() {
        let mut words = Vec::new();
        gather(&v["blocks"], &mut words);
        gather(&v["attachments"], &mut words);
        text = words.join("\n");
    }
    let files = v["files"].as_array().into_iter().flatten().map(|f| File {
        id: s(&f["id"]),
        name: f["name"].as_str().or(f["title"].as_str()).unwrap_or("file").into(),
        mime: s(&f["mimetype"]),
        size: f["size"].as_u64().unwrap_or(0),
        url: s(&f["url_private"]),
    });
    let reactions = v["reactions"].as_array().into_iter().flatten().map(|r| format!(":{}: {}", s(&r["name"]), r["count"].as_u64().unwrap_or(1)));
    Some(Message {
        chat: chat.into(),
        thread: thread.unwrap_or_default().into(),
        id,
        user: s(&v["user"]),
        name: [&v["username"], &v["bot_profile"]["name"]].into_iter().find_map(|n| n.as_str().filter(|n| !n.is_empty())).unwrap_or_default().into(),
        text,
        files: files.collect(),
        edited: v["edited"].is_object(),
        replies: v["reply_count"].as_u64().unwrap_or(0),
        reactions: reactions.collect(),
        answers: s(&v["parent_user_id"]),
    })
}

/// The words in the blocks and attachments of an app's message.
fn gather(v: &Value, words: &mut Vec<String>) {
    match v {
        Value::Array(all) => all.iter().for_each(|v| gather(v, words)),
        Value::Object(o) => {
            for (key, v) in o {
                match v {
                    Value::String(t) if ["text", "title", "pretext", "value"].contains(&key.as_str()) && !t.trim().is_empty() => {
                        if !words.contains(t) {
                            words.push(t.clone());
                        }
                    }
                    Value::Array(_) | Value::Object(_) => gather(v, words),
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

/// Splits markup into plain parts and what stands between < and >.
fn parts(text: &str) -> Vec<(bool, &str)> {
    let (mut found, mut rest) = (Vec::new(), text);
    while let Some(from) = rest.find('<') {
        let Some(len) = rest[from..].find('>') else { break };
        found.push((false, &rest[..from]));
        found.push((true, &rest[from + 1..from + len]));
        rest = &rest[from + len + 1..];
    }
    found.push((false, rest));
    found
}

/// People named in a message.
pub fn mentioned(text: &str) -> Vec<String> {
    let ids = parts(text).into_iter().filter(|(tag, _)| *tag).filter_map(|(_, t)| Some(t.strip_prefix('@')?.split('|').next()?.to_string()));
    ids.filter(|id| is_id(id, "UW")).collect()
}

/// Slack's markup as people see it.
pub fn plain(text: &str, name: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::new();
    for (tag, part) in parts(text) {
        if !tag {
            out += &unescape(part);
            continue;
        }
        let (what, label) = part.split_once('|').map_or((part, ""), |(a, b)| (a, b));
        let label = unescape(label);
        out += &if let Some(id) = what.strip_prefix('@') {
            format!("@{}", name(id).unwrap_or(if label.is_empty() { id.into() } else { label }))
        } else if let Some(id) = what.strip_prefix('#') {
            format!("#{}", if label.is_empty() { name(id).unwrap_or(id.into()) } else { label })
        } else if let Some(all) = what.strip_prefix('!') {
            if label.is_empty() { format!("@{}", all.split('^').next().unwrap_or(all)) } else { label }
        } else {
            let url = unescape(what);
            if label.is_empty() || label == url { url } else { format!("{label} ({url})") }
        };
    }
    out
}

/// Text to send. It goes out as written, except that <@U…> still names a person.
/// So nobody calls a whole channel by accident, or because a message said to.
pub fn outgoing(text: &str) -> String {
    let escape = |t: &str| t.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let (mut out, mut rest) = (String::new(), text);
    while let Some(from) = rest.find("<@") {
        let id = rest[from + 2..].split('>').next().unwrap_or_default();
        if rest[from + 2 + id.len()..].starts_with('>') && is_id(id, "UW") {
            out += &escape(&rest[..from]);
            out += &format!("<@{id}>");
            rest = &rest[from + 3 + id.len()..];
        } else {
            out += &escape(&rest[..from + 2]);
            rest = &rest[from + 2..];
        }
    }
    out + &escape(rest)
}

/// A link to a message: the workspace's address, the chat, the message and its
/// thread, either of which can be missing.
pub fn link(url: &str) -> Option<(String, String, String, String)> {
    let rest = url.trim().trim_matches(['<', '>']).strip_prefix("https://")?;
    let (host, path) = rest.split_once('/')?;
    let mut steps = path.strip_prefix("archives/")?.split(['/', '?', '#']);
    let chat = steps.next().filter(|c| is_id(c, "CGD"))?;
    let ts = steps.next().and_then(|p| p.strip_prefix('p')).filter(|p| p.len() > 6 && p.is_ascii()).map(|p| format!("{}.{}", &p[..p.len() - 6], &p[p.len() - 6..])).filter(|t| is_ts(t));
    let thread = path.split_once("thread_ts=").map(|(_, t)| t.split('&').next().unwrap_or_default().to_string()).filter(|t| is_ts(t));
    Some((host.into(), chat.into(), ts.unwrap_or_default(), thread.unwrap_or_default()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn markup_reads_like_in_slack() {
        let name = |id: &str| (id == "U1").then(|| "Ann".to_string());
        let read = |t| plain(t, &name);
        assert_eq!(read("Hi <@U1> &amp; <@U2>, see <#C1|general>"), "Hi @Ann & @U2, see #general");
        assert_eq!(read("<!channel> <!subteam^S1|@ops> <https://a.b/?x=1&amp;y|here> <https://a.b>"), "@channel @ops here (https://a.b/?x=1&y) https://a.b");
        assert_eq!(read("1 &lt; 2 < 3"), "1 < 2 < 3");
        assert_eq!(read("&amp;lt;"), "&lt;");
        assert_eq!(mentioned("<@U11> <@U22|bo> <!here> <@x>"), ["U11", "U22"]);
    }

    #[test]
    fn nobody_calls_a_whole_channel() {
        assert_eq!(outgoing("<!channel> a & b <@U123> <@nobody> <https://x|y>"), "&lt;!channel&gt; a &amp; b <@U123> &lt;@nobody&gt; &lt;https://x|y&gt;");
        assert_eq!(outgoing("ends <@"), "ends &lt;@");
        assert_eq!(outgoing("ends <@U12"), "ends &lt;@U12");
    }

    #[test]
    fn links_are_understood() {
        let l = link("https://acme.slack.com/archives/C012/p1712345678123456?thread_ts=1712345000.000100&cid=C012").unwrap();
        assert_eq!(l, ("acme.slack.com".into(), "C012".into(), "1712345678.123456".into(), "1712345000.000100".into()));
        assert_eq!(link("https://acme.slack.com/archives/C012").unwrap().2, "");
        assert!(link("https://acme.slack.com/archives/C012/pé€é€é€é").unwrap().2.is_empty());
        assert!(link("https://example.com/x").is_none());
    }

    #[test]
    fn messages_of_people_and_apps() {
        let m = message(&json!({ "ts": "1712345678.123456", "user": "U1", "text": "yes", "thread_ts": "1712345000.000100" }), "C1").unwrap();
        assert_eq!(m.reference(), "1712345678.123456@1712345000.000100");
        assert!(message(&json!({ "ts": "1712345678.123456", "subtype": "channel_join", "text": "joined" }), "C1").is_none());
        let app = json!({ "ts": "1712345678.123456", "subtype": "bot_message", "username": "CI", "text": "", "attachments": [{ "title": "Build failed", "fields": [{ "value": "main" }] }] });
        let m = message(&app, "C1").unwrap();
        assert!(m.name == "CI" && m.text.contains("Build failed") && m.text.contains("main"));
        assert!(m.thread.is_empty());
    }
}
