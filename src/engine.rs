//! Knows the workspaces with their chats and people, and reads and sends
//! messages. Everything from Slack stays in memory.
use crate::slack::{Fault, MAX_FILE, Slack};
use crate::store::{Account, Letter, Store, lock, now, private_dir};
use crate::text::{self, File, Message, cut};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long the lists of chats and people count as current.
const FRESH: Duration = Duration::from_secs(600);
/// Slack's search needs a moment to know a message, so what is new is looked for
/// a little further back than it was asked for last.
const OVERLAP: i64 = 600;
const DAY: i64 = 86_400;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Kind {
    #[default]
    Channel,
    Private,
    Group,
    Direct,
}

#[derive(Clone, Debug, Default)]
pub struct Chat {
    pub account: String,
    /// A chat's id, or a person's when there is no chat with them yet
    pub id: String,
    pub name: String,
    pub kind: Kind,
    /// Whom a direct chat is with
    pub user: String,
    /// People outside the user's organization can read it
    pub outside: bool,
}
impl Chat {
    pub fn stranger(&self) -> bool {
        text::is_id(&self.id, "UW")
    }
    pub fn personal(&self) -> bool {
        matches!(self.kind, Kind::Group | Kind::Direct)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Person {
    pub name: String,
    pub real: String,
    pub handle: String,
    pub bot: bool,
    pub gone: bool,
    pub outside: bool,
}

/// What is known of one workspace while the extension runs.
#[derive(Default)]
struct Room {
    people: Mutex<HashMap<String, Person>>,
    everyone: tokio::sync::Mutex<Option<Instant>>,
    chats: tokio::sync::Mutex<Option<(Instant, Vec<Chat>)>>,
    problem: Mutex<String>,
    /// Which messages each thread was told of, by its cursor's name
    told: Mutex<HashMap<String, HashSet<String>>>,
}

pub struct Engine {
    pub store: Arc<Store>,
    pub slack: Slack,
    rooms: Mutex<HashMap<String, Arc<Room>>>,
    synced: tokio::sync::Mutex<Option<Instant>>,
}

#[derive(Default)]
pub struct News {
    pub messages: Vec<Message>,
    /// How many came in elsewhere, by chat
    pub others: Vec<(String, usize)>,
    pub more: bool,
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or_default().into()
}

impl Engine {
    pub fn new(store: Arc<Store>, slack: Slack) -> Arc<Self> {
        Arc::new(Self { store, slack, rooms: Default::default(), synced: Default::default() })
    }

    pub fn start(self: &Arc<Self>) {
        let engine = self.clone();
        tokio::spawn(async move {
            let (mut round, mut was) = (0u32, false);
            loop {
                if round.is_multiple_of(360) {
                    engine.store.tidy(false);
                }
                // The user may be signing in right now, or just did.
                let showing = engine.slack.showing();
                if showing || was {
                    let _ = engine.sync(Duration::ZERO).await;
                }
                was = showing;
                engine.slack.rest().await;
                round = round.wrapping_add(1);
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
    }

    /// Looks up which workspaces the user is signed in to, unless that was done
    /// lately.
    pub async fn sync(&self, age: Duration) -> Result<(), Fault> {
        let mut at = self.synced.lock().await;
        if at.is_some_and(|t| t.elapsed() < age) {
            return Ok(());
        }
        let teams = self.slack.teams().await?;
        *at = Some(Instant::now());
        self.store.sync(&teams).map_err(|e| Fault::new(e.to_string(), false))
    }

    /// Deletes the sign-in and everything kept here.
    pub async fn forget(&self) -> Result<()> {
        self.slack.forget().await?;
        lock(&self.rooms).clear();
        *self.synced.lock().await = None;
        self.store.clear()
    }

    fn room(&self, account: &str) -> Arc<Room> {
        lock(&self.rooms).entry(account.into()).or_default().clone()
    }

    pub fn problem(&self, account: &str) -> String {
        lock(&self.room(account).problem).clone()
    }

    async fn call(&self, a: &Account, method: &str, args: &[(&str, &str)]) -> Result<Value, Fault> {
        let result = self.slack.call(&a.id, method, args).await;
        let room = self.room(&a.id);
        let mut problem = lock(&room.problem);
        let before = problem.clone();
        match &result {
            Ok(_) => problem.clear(),
            Err(e) if e.signed_out() => *problem = e.text.clone(),
            Err(_) => {}
        }
        if *problem != before {
            self.store.changed();
        }
        result
    }

    // ── People and chats ──────────────────────────────────────────
    fn learn(&self, a: &Account, v: &Value) {
        let Some(id) = v["id"].as_str() else { return };
        let p = &v["profile"];
        let first = |all: &[&Value]| all.iter().find_map(|v| v.as_str().filter(|t| !t.trim().is_empty())).map(|t| cut(t, 80)).unwrap_or_default();
        let real = first(&[&p["real_name"], &v["real_name"], &v["name"]]);
        let person = Person {
            handle: s(&v["name"]),
            name: first(&[&p["display_name"], &p["real_name"], &v["real_name"], &v["name"]]),
            real,
            bot: v["is_bot"] == true || id == "USLACKBOT",
            gone: v["deleted"] == true,
            outside: v["is_stranger"] == true || v["is_restricted"] == true || v["team_id"].as_str().is_some_and(|t| t != a.id && v["enterprise_user"].is_null()),
        };
        lock(&self.room(&a.id).people).insert(id.into(), person);
    }

    /// The whole list of people, for finding someone by name.
    async fn everyone(&self, a: &Account) -> Result<(), Fault> {
        let room = self.room(&a.id);
        let mut at = room.everyone.lock().await;
        if at.is_some_and(|t| t.elapsed() < FRESH * 6) {
            return Ok(());
        }
        let mut cursor = String::new();
        for _ in 0..15 {
            let page = self.call(a, "users.list", &[("limit", "1000"), ("cursor", &cursor)]).await?;
            page["members"].as_array().into_iter().flatten().for_each(|v| self.learn(a, v));
            cursor = s(&page["response_metadata"]["next_cursor"]);
            if cursor.is_empty() {
                break;
            }
        }
        *at = Some(Instant::now());
        Ok(())
    }

    /// Looks up names that aren't known yet. Without one, its id is shown.
    pub async fn know(&self, a: &Account, ids: impl IntoIterator<Item = String>) {
        let room = self.room(&a.id);
        let unknown = |ids: HashSet<String>| {
            let people = lock(&room.people);
            ids.into_iter().filter(|id| text::is_id(id, "UW") && !people.contains_key(id)).collect::<HashSet<_>>()
        };
        let mut ids = unknown(ids.into_iter().collect());
        if ids.len() > 20 && self.everyone(a).await.is_ok() {
            ids = unknown(ids);
        }
        let ids: Vec<String> = ids.into_iter().take(60).collect();
        for some in ids.chunks(10) {
            let asked = some.iter().map(|id| async move { self.call(a, "users.info", &[("user", id)]).await });
            for v in futures_util::future::join_all(asked).await.into_iter().flatten() {
                self.learn(a, &v["user"]);
            }
        }
    }
    pub fn person(&self, account: &str, id: &str) -> Option<Person> {
        lock(&self.room(account).people).get(id).cloned()
    }

    fn chat_from(&self, a: &Account, v: &Value) -> Option<Chat> {
        let user = s(&v["user"]);
        let kind = if v["is_im"] == true {
            Kind::Direct
        } else if v["is_mpim"] == true {
            Kind::Group
        } else if v["is_private"] == true || v["is_group"] == true {
            Kind::Private
        } else {
            Kind::Channel
        };
        let person = self.person(&a.id, &user);
        let name = match kind {
            Kind::Direct => person.as_ref().map_or(user.clone(), |p| p.name.clone()),
            // Named mpdm-ann--bo--me-1
            Kind::Group => {
                let me = self.person(&a.id, &a.user_id).map(|p| p.handle).unwrap_or_default();
                let name = s(&v["name"]);
                let inner = name.strip_prefix("mpdm-").and_then(|n| n.rsplit_once('-')).map_or(name.as_str(), |(n, _)| n);
                inner.split("--").filter(|n| *n != me).collect::<Vec<_>>().join(", ")
            }
            _ => s(&v["name"]),
        };
        let outside = v["is_ext_shared"] == true || person.is_some_and(|p| p.outside);
        Some(Chat { account: a.id.clone(), id: v["id"].as_str()?.into(), name, kind, user, outside })
    }

    /// The chats the user is in, also the hidden ones.
    pub async fn chats(&self, a: &Account) -> Result<Vec<Chat>, Fault> {
        let room = self.room(&a.id);
        let mut known = room.chats.lock().await;
        if let Some((at, chats)) = &*known
            && at.elapsed() < FRESH
        {
            return Ok(chats.clone());
        }
        let (mut found, mut cursor) = (Vec::new(), String::new());
        for _ in 0..20 {
            let args = [("types", "public_channel,private_channel,mpim,im"), ("exclude_archived", "true"), ("limit", "500"), ("cursor", cursor.as_str())];
            let page = self.call(a, "users.conversations", &args).await?;
            found.extend(page["channels"].as_array().into_iter().flatten().cloned());
            cursor = s(&page["response_metadata"]["next_cursor"]);
            if cursor.is_empty() {
                break;
            }
        }
        self.know(a, found.iter().map(|v| s(&v["user"])).chain([a.user_id.clone()])).await;
        let chats: Vec<Chat> = found.iter().filter_map(|v| self.chat_from(a, v)).collect();
        *known = Some((Instant::now(), chats.clone()));
        Ok(chats)
    }

    /// One chat by its id, also a channel the user isn't in.
    pub async fn chat(&self, a: &Account, id: &str) -> Result<Chat, Fault> {
        if let Some(chat) = self.chats(a).await?.into_iter().find(|c| c.id == id) {
            return Ok(chat);
        }
        let v = self.call(a, "conversations.info", &[("channel", id)]).await?;
        self.know(a, [s(&v["channel"]["user"])]).await;
        self.chat_from(a, &v["channel"]).ok_or_else(|| Fault::new("Slack doesn't know that chat", false))
    }

    /// Someone by their id. Answers with the direct chat, if there is one.
    pub async fn with(&self, a: &Account, user: &str) -> Result<Chat> {
        if let Some(chat) = self.chats(a).await?.into_iter().find(|c| c.kind == Kind::Direct && c.user == user) {
            return Ok(chat);
        }
        self.know(a, [user.to_string()]).await;
        let person = self.person(&a.id, user).context("Slack doesn't know that person")?;
        Ok(stranger(a, user, &person))
    }

    /// People without a direct chat whose name matches.
    pub async fn people(&self, a: &Account, needle: &str) -> Result<Vec<Chat>> {
        self.everyone(a).await?;
        let known: HashSet<String> = self.chats(a).await?.into_iter().map(|c| c.user).collect();
        let needle = needle.trim_start_matches('@').to_lowercase();
        let room = self.room(&a.id);
        let people = lock(&room.people);
        let fits = people.iter().filter(|(id, p)| {
            !p.gone && !p.bot && **id != a.user_id && !known.contains(*id) && (p.name.to_lowercase().contains(&needle) || p.real.to_lowercase().contains(&needle))
        });
        Ok(fits.map(|(id, p)| stranger(a, id, p)).collect())
    }

    // ── Reading ───────────────────────────────────────────────────
    async fn meet(&self, a: &Account, messages: &[Message]) {
        let ids = messages.iter().flat_map(|m| text::mentioned(&m.text).into_iter().chain([m.user.clone()]));
        self.know(a, ids).await;
    }

    /// Messages of a chat, or of one thread in it, oldest first. Also says whether
    /// there are more.
    pub async fn read(&self, a: &Account, chat: &str, thread: &str, after: Option<i64>, before: Option<i64>, limit: i64) -> Result<(Vec<Message>, bool)> {
        let (after, before) = (after.unwrap_or(0).to_string(), before.map_or(String::new(), |t| t.to_string()));
        let limit = limit.to_string();
        let mut args = vec![("channel", chat), ("limit", limit.as_str())];
        if after != "0" {
            args.push(("oldest", &after));
        }
        if !before.is_empty() {
            args.push(("latest", &before));
        }
        let page = if thread.is_empty() {
            self.call(a, "conversations.history", &args).await?
        } else {
            args.push(("ts", thread));
            self.call(a, "conversations.replies", &args).await?
        };
        let mut found: Vec<Message> = page["messages"].as_array().into_iter().flatten().filter_map(|v| text::message(v, chat)).collect();
        found.sort_by(|a, b| a.id.cmp(&b.id));
        self.meet(a, &found).await;
        Ok((found, page["has_more"] == true))
    }

    /// One message by the reference agents get: its time, and its thread if any.
    pub async fn message(&self, a: &Account, chat: &str, reference: &str) -> Result<Message> {
        let (id, thread) = reference.trim_matches(['[', ']']).split_once('@').unwrap_or((reference.trim_matches(['[', ']']), ""));
        if !text::is_ts(id) || !(thread.is_empty() || text::is_ts(thread)) {
            bail!("“{reference}” isn't a message id. `read` shows them in square brackets.");
        }
        let mut args = vec![("channel", chat), ("oldest", id), ("latest", id), ("inclusive", "true"), ("limit", "5")];
        let method = if thread.is_empty() { "conversations.history" } else { "conversations.replies" };
        if !thread.is_empty() {
            args.push(("ts", thread));
        }
        let page = self.call(a, method, &args).await?;
        let found = page["messages"].as_array().into_iter().flatten().filter_map(|v| text::message(v, chat)).find(|m| m.id == id);
        let found = found.context("That message isn't in this chat. An answer in a thread needs its whole id, with the part after the @.")?;
        self.meet(a, std::slice::from_ref(&found)).await;
        Ok(found)
    }

    /// One page of Slack's search, newest first, with the chats as Slack names them.
    async fn page(&self, a: &Account, query: &str, page: u32, count: i64) -> Result<(Vec<Message>, bool), Fault> {
        let (page, count) = (page.to_string(), count.to_string());
        let args = [("query", query), ("sort", "timestamp"), ("sort_dir", "desc"), ("count", count.as_str()), ("page", page.as_str())];
        let r = self.call(a, "search.messages", &args).await?;
        let r = &r["messages"];
        let found = r["matches"].as_array().into_iter().flatten().filter_map(|v| text::message(v, v["channel"]["id"].as_str()?)).collect();
        Ok((found, r["paging"]["pages"].as_u64().unwrap_or(1) > r["paging"]["page"].as_u64().unwrap_or(1)))
    }

    pub async fn search(&self, a: &Account, query: &str, limit: i64) -> Result<Vec<Message>> {
        let (mut found, _) = self.page(a, query, 1, limit).await?;
        found.retain(|m| !a.hides(&m.chat));
        self.meet(a, &found).await;
        Ok(found)
    }

    /// Everything since a moment, as far as search goes back. Also says whether
    /// that was all.
    async fn since(&self, a: &Account, from: i64) -> Result<(Vec<Message>, bool)> {
        // Search counts in whole days, and not the one it is given.
        let day = jiff::Timestamp::from_second(from - 2 * DAY)?.to_zoned_datetime(jiff::tz::TimeZone::UTC).strftime("%Y-%m-%d").to_string();
        let mut found = Vec::new();
        for page in 1..=3 {
            let (some, more) = self.page(a, &format!("after:{day}"), page, 100).await?;
            let done = !more || some.last().is_none_or(|m| m.at() < from);
            found.extend(some);
            if done {
                return Ok((found, true));
            }
        }
        // A busy workspace. What is meant for the user must not drown in it.
        for query in [format!("to:me after:{day}"), format!("<@{}> after:{day}", a.user_id)] {
            found.extend(self.page(a, &query, 1, 100).await?.0);
        }
        Ok((found, false))
    }

    /// What came in since this thread last asked, or in the last day. Without
    /// `all`, only what is meant for the user; the rest is counted.
    pub async fn news(&self, thread: &str, a: &Account, all: bool, limit: usize) -> Result<News> {
        let key = format!("{thread}|{}|{}", a.id, if all { "all" } else { "direct" });
        let asked = now();
        let from = self.store.cursor(&key).map_or(asked - DAY, |t| t - OVERLAP);
        let chats: HashMap<String, Chat> = self.chats(a).await?.into_iter().map(|c| (c.id.clone(), c)).collect();
        let room = self.room(&a.id);
        let (mut found, complete) = self.since(a, from).await?;
        let mut seen: HashSet<String> = lock(&room.told).get(&key).cloned().unwrap_or_default();
        let name = |m: &Message| format!("{} {}", m.id, m.chat);
        found.sort_by(|a, b| a.id.cmp(&b.id));
        let mut once = HashSet::new();
        found.retain(|m| m.at() >= from && m.user != a.user_id && !a.hides(&m.chat) && !seen.contains(&name(m)) && once.insert(name(m)));
        let mut news = News { more: !complete, ..News::default() };
        let mut others: HashMap<String, usize> = HashMap::new();
        for m in found {
            // A direct chat that began just now isn't in the list yet.
            let personal = chats.get(&m.chat).map_or(m.chat.starts_with('D'), Chat::personal);
            if personal || m.mentions(&a.user_id) || m.answers == a.user_id || (all && chats.contains_key(&m.chat)) {
                news.messages.push(m);
            } else if chats.contains_key(&m.chat) {
                *others.entry(m.chat).or_default() += 1;
            }
        }
        news.others = others.into_iter().collect();
        news.others.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
        let mut cursor = asked;
        if news.messages.len() > limit {
            news.messages.truncate(limit);
            news.more = true;
            cursor = news.messages.last().map_or(asked, Message::at);
        }
        self.meet(a, &news.messages).await;
        // Only now, so that nothing counts as told when the call failed.
        seen.extend(news.messages.iter().map(name));
        seen.retain(|n| text::seconds(n) >= cursor - OVERLAP);
        lock(&room.told).insert(key.clone(), seen);
        self.store.set_cursor(&key, cursor)?;
        Ok(news)
    }

    /// Downloads a file, once, and says where it is.
    pub async fn file(&self, a: &Account, file: &File) -> Result<PathBuf> {
        if file.size > MAX_FILE {
            bail!("That file is {} MB, more than the {} MB this extension handles", file.size / 1_048_576, MAX_FILE / 1_048_576);
        }
        if !text::is_id(&file.id, "F") || file.url.is_empty() {
            bail!("Slack doesn't give that file out");
        }
        let folder = self.store.home.join("files").join(&a.id);
        private_dir(&folder)?;
        // Named after its id, never after what a sender chose. The ending may only
        // have letters and digits.
        let ending = file.name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).filter(|e| (1..=8).contains(&e.len()) && e.bytes().all(|b| b.is_ascii_alphanumeric()));
        let path = folder.join(format!("{}.{}", file.id, ending.unwrap_or("bin".into())));
        if !path.exists() {
            self.slack.download(&file.url, &path).await?;
        }
        Ok(path)
    }

    // ── Writing ───────────────────────────────────────────────────
    /// Sends a message and answers with its reference.
    pub async fn deliver(&self, letter: &Letter) -> Result<String, Fault> {
        let before = |e: anyhow::Error| Fault::new(e.to_string(), false);
        let a = self.store.account(&letter.account).map_err(before)?;
        let safe = |e: Fault| Fault { maybe_done: false, ..e };
        let chat = if text::is_id(&letter.chat, "UW") {
            let r = self.call(&a, "conversations.open", &[("users", &letter.chat)]).await.map_err(safe)?;
            *self.room(&a.id).chats.lock().await = None;
            s(&r["channel"]["id"])
        } else {
            letter.chat.clone()
        };
        let words = text::outgoing(&letter.text);
        let Some(path) = &letter.file else {
            let mut args = vec![("channel", chat.as_str()), ("text", words.as_str())];
            if !letter.thread.is_empty() {
                args.push(("thread_ts", &letter.thread));
            }
            let r = self.call(&a, "chat.postMessage", &args).await?;
            let id = s(&r["ts"]);
            return Ok(if letter.thread.is_empty() { id } else { format!("{id}@{}", letter.thread) });
        };
        let data = tokio::fs::read(path).await.map_err(|_| before(anyhow!("the file to send is gone")))?;
        let length = data.len().to_string();
        let place = self.call(&a, "files.getUploadURLExternal", &[("filename", &letter.file_name), ("length", &length)]).await.map_err(safe)?;
        self.slack.upload(place["upload_url"].as_str().unwrap_or_default(), data).await?;
        let files = json!([{ "id": place["file_id"], "title": letter.file_name }]).to_string();
        let mut args = vec![("files", files.as_str()), ("channel_id", chat.as_str())];
        if !words.is_empty() {
            args.push(("initial_comment", &words));
        }
        if !letter.thread.is_empty() {
            args.push(("thread_ts", &letter.thread));
        }
        self.call(&a, "files.completeUploadExternal", &args).await?;
        // Slack doesn't say which message the file became.
        Ok(String::new())
    }

    pub async fn react(&self, a: &Account, m: &Message, emoji: &str, remove: bool) -> Result<(), Fault> {
        let method = if remove { "reactions.remove" } else { "reactions.add" };
        match self.call(a, method, &[("channel", &m.chat), ("timestamp", &m.id), ("name", emoji)]).await {
            Err(e) if e.code != "already_reacted" && e.code != "no_reaction" => Err(e),
            _ => Ok(()),
        }
    }
}

fn stranger(a: &Account, id: &str, p: &Person) -> Chat {
    Chat { account: a.id.clone(), id: id.into(), name: p.name.clone(), kind: Kind::Direct, user: id.into(), outside: p.outside }
}
