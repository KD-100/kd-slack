//! Asks Slack, by way of the hidden page of `window.rs`. That page has the
//! user's sign-in, and only Slack's answers come back from it.
use crate::store::{Account, Store, lock};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::oneshot;

/// Large enough for what people send each other, small enough for memory.
pub const MAX_FILE: u64 = 64 * 1024 * 1024;
/// The longest wait Slack may ask for before we give up instead.
const PATIENCE: u64 = 30;
/// Without use, the hidden page is closed after this.
const IDLE: Duration = Duration::from_secs(600);

#[derive(Debug)]
pub struct Fault {
    /// Slack's own word for it, or empty when Slack wasn't reached
    pub code: String,
    pub text: String,
    /// Trying again could do it twice.
    pub maybe_done: bool,
}
impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}
impl std::error::Error for Fault {}

impl Fault {
    pub fn new(text: impl Into<String>, maybe_done: bool) -> Self {
        Self { code: String::new(), text: text.into(), maybe_done }
    }
    /// The sign-in itself is no good, so trying again won't help.
    pub fn signed_out(&self) -> bool {
        ["invalid_auth", "not_authed", "token_revoked", "token_expired", "account_inactive"].contains(&self.code.as_str())
    }
    fn refused(answer: &Value) -> Self {
        let code = answer["error"].as_str().unwrap_or("unknown_error").to_string();
        let text = match code.as_str() {
            "invalid_auth" | "not_authed" | "token_revoked" | "token_expired" => "Slack signed the user out of this workspace. They can sign in again in the Slack window, from the extension's page.".into(),
            "account_inactive" => "This Slack account was deactivated.".into(),
            "ratelimited" => "Slack asks to slow down. Try again in a minute.".into(),
            "channel_not_found" => "Slack doesn't know that chat, or the user can't see it.".into(),
            "not_in_channel" => "The user isn't in that channel.".into(),
            "is_archived" => "That channel is archived.".into(),
            "restricted_action" | "restricted_action_read_only_channel" => "The workspace doesn't let the user write there.".into(),
            "access_denied" | "team_access_not_granted" | "org_login_required" | "enterprise_is_restricted" => "The workspace doesn't allow this.".into(),
            other => format!("Slack refused: {other}"),
        };
        // Without a proper word from Slack, nobody knows.
        let maybe_done = ["unknown_error", "internal_error", "fatal_error", "request_timeout", "service_unavailable"].contains(&code.as_str());
        Self { code, text, maybe_done }
    }
}

type Waiting = Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>;

/// The program with the pages, while it runs.
struct Pages {
    _child: Child,
    stdin: ChildStdin,
    waiting: Waiting,
    ended: Arc<AtomicBool>,
    used: Instant,
}

pub struct Slack {
    http: reqwest::Client,
    store: Arc<Store>,
    pages: tokio::sync::Mutex<Option<Pages>>,
    next: AtomicU64,
    showing: Arc<AtomicBool>,
    /// Talking to a stand-in on this computer
    local: bool,
    #[cfg(test)]
    pub fake: String,
}

impl Slack {
    pub fn new(store: Arc<Store>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("KDCode/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(200))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            http,
            store,
            pages: Default::default(),
            next: 1.into(),
            showing: Default::default(),
            local: std::env::var("KD_SLACK_WEB").is_ok_and(|b| b.starts_with("http://127.0.0.1:")),
            #[cfg(test)]
            fake: String::new(),
        })
    }

    // ── The pages ─────────────────────────────────────────────────
    fn start(&self) -> Result<Pages> {
        let mut child = Command::new(std::env::current_exe()?)
            .args(["window", &self.store.window()?])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else { bail!("Slack's page didn't start") };
        let (waiting, ended): (Waiting, Arc<AtomicBool>) = Default::default();
        let (answers, over, showing, store) = (waiting.clone(), ended.clone(), self.showing.clone(), self.store.clone());
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                if let Some(open) = v["window"].as_bool() {
                    showing.store(open, Ordering::Relaxed);
                    store.changed();
                } else if let Some(answer) = v["id"].as_u64().and_then(|id| lock(&answers).remove(&id)) {
                    let _ = answer.send(v);
                }
            }
            over.store(true, Ordering::Relaxed);
            showing.store(false, Ordering::Relaxed);
            // Whoever still waits hears that nothing will come.
            lock(&answers).clear();
            store.changed();
        });
        Ok(Pages { _child: child, stdin, waiting, ended, used: Instant::now() })
    }

    /// Hands something to the pages, and starts them first where that is needed.
    async fn tell(&self, mut v: Value) -> Result<oneshot::Receiver<Value>, Fault> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        v["id"] = id.into();
        let (answer, heard) = oneshot::channel();
        let mut pages = self.pages.lock().await;
        if pages.as_ref().is_some_and(|p| p.ended.load(Ordering::Relaxed)) {
            *pages = None;
        }
        if pages.is_none() {
            *pages = Some(self.start().map_err(|e| Fault::new(format!("Slack's page couldn't be started: {e}"), false))?);
        }
        let Some(p) = pages.as_mut() else { return Err(Fault::new("Slack's page couldn't be started", false)) };
        p.used = Instant::now();
        lock(&p.waiting).insert(id, answer);
        if p.stdin.write_all(format!("{v}\n").as_bytes()).await.is_err() || p.stdin.flush().await.is_err() {
            *pages = None;
            return Err(Fault::new("Slack's page closed", false));
        }
        Ok(heard)
    }

    async fn ask(&self, v: Value, wait: Duration) -> Result<Value, Fault> {
        let heard = self.tell(v).await?;
        let answer = match tokio::time::timeout(wait, heard).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => return Err(Fault::new("Slack's page closed before it answered", true)),
            Err(_) => return Err(Fault::new("Slack didn't answer in time", true)),
        };
        if let Some(e) = answer["unsent"].as_str() {
            return Err(Fault::new(e, false));
        }
        if let Some(e) = answer["failed"].as_str() {
            return Err(Fault::new(format!("Slack couldn't be reached: {e}"), true));
        }
        Ok(answer)
    }

    /// Closes the hidden page when nobody has used it for a while.
    pub async fn rest(&self) {
        let mut pages = self.pages.lock().await;
        let idle = pages.as_ref().is_some_and(|p| p.used.elapsed() > IDLE && lock(&p.waiting).is_empty());
        if idle && !self.showing() {
            *pages = None;
        }
    }
    pub async fn stop(&self) {
        *self.pages.lock().await = None;
    }
    /// Whether the user has the Slack window open.
    pub fn showing(&self) -> bool {
        self.showing.load(Ordering::Relaxed)
    }
    pub async fn show(&self, url: Option<&str>) -> Result<(), Fault> {
        self.tell(json!({ "do": "show", "url": url })).await.map(|_| ())
    }

    /// Deletes the sign-in from this computer.
    pub async fn forget(&self) -> Result<()> {
        let mut pages = self.pages.lock().await;
        *pages = None;
        // WebKit needs a moment to let go of it.
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_millis(700)).await;
            let done = Command::new(std::env::current_exe()?).args(["forget", &self.store.window()?]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().await?;
            if done.success() {
                return Ok(());
            }
        }
        bail!("The sign-in couldn't be deleted. Sign out in the Slack window instead.")
    }

    /// The workspaces the user is signed in to.
    pub async fn teams(&self) -> Result<Vec<Account>, Fault> {
        #[cfg(test)]
        if !self.fake.is_empty() {
            return Ok(self.store.accounts().into_iter().filter(|a| a.signed_in).collect());
        }
        let answer = self.ask(json!({ "do": "teams" }), Duration::from_secs(40)).await?;
        let Some(all) = answer["teams"].as_array() else { return Err(Fault::new("Slack's page didn't say which workspaces there are", false)) };
        let s = |v: &Value| v.as_str().unwrap_or_default().to_string();
        Ok(all
            .iter()
            .filter(|t| crate::text::is_id(t["id"].as_str().unwrap_or_default(), "TE"))
            .map(|t| {
                let name = crate::text::cut(&s(&t["name"]), 36);
                Account { id: s(&t["id"]), label: name.clone(), team: name, user_id: s(&t["user"]), url: s(&t["url"]), ..Account::default() }
            })
            .collect())
    }

    pub async fn call(&self, team: &str, method: &str, args: &[(&str, &str)]) -> Result<Value, Fault> {
        let mut tries = 0;
        loop {
            tries += 1;
            let answer = self.once(team, method, args).await?;
            if answer["status"] == 429 {
                let wait = answer["retry"].as_u64().filter(|w| *w > 0).unwrap_or(5);
                if tries < 3 && wait <= PATIENCE {
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                    continue;
                }
                return Err(Fault::refused(&json!({ "error": "ratelimited" })));
            }
            let body = &answer["body"];
            return if body["ok"] == true { Ok(body.clone()) } else { Err(Fault::refused(body)) };
        }
    }

    async fn once(&self, team: &str, method: &str, args: &[(&str, &str)]) -> Result<Value, Fault> {
        #[cfg(test)]
        if !self.fake.is_empty() {
            let r = self.http.post(format!("{}{method}", self.fake)).bearer_auth(format!("x-{}", &team[1..])).form(args).send().await.unwrap();
            let status = r.status().as_u16();
            let retry: u64 = r.headers().get("retry-after").map_or(0, |w| w.to_str().unwrap().parse().unwrap());
            return Ok(json!({ "status": status, "retry": retry, "body": serde_json::from_slice::<Value>(&r.bytes().await.unwrap()).unwrap() }));
        }
        let args: HashMap<&str, &str> = args.iter().filter(|(_, v)| !v.is_empty()).copied().collect();
        self.ask(json!({ "do": "call", "team": team, "method": method, "args": args }), Duration::from_secs(60)).await
    }

    /// Whether an address is one where Slack keeps files.
    fn ours(&self, url: &str) -> bool {
        if self.local || cfg!(test) && url.starts_with("http://127.0.0.1:") {
            return url.starts_with("http://127.0.0.1:");
        }
        reqwest::Url::parse(url).is_ok_and(|u| u.scheme() == "https" && u.host_str().is_some_and(|h| h.starts_with("files") && h.ends_with(".slack.com")))
    }

    pub async fn download(&self, url: &str, to: &Path) -> Result<()> {
        if !self.ours(url) {
            bail!("That file isn't kept at Slack, so it can only be opened there");
        }
        #[cfg(test)]
        if !self.fake.is_empty() {
            return crate::store::write_private(to, &self.http.get(url).send().await?.bytes().await?);
        }
        let part = to.with_extension("part");
        let _ = std::fs::remove_file(&part);
        let done = self.ask(json!({ "do": "file", "url": url, "path": part }), Duration::from_secs(200)).await;
        if let Err(e) = done {
            let _ = std::fs::remove_file(&part);
            bail!("The file couldn't be downloaded: {e}");
        }
        if std::fs::metadata(&part)?.len() > MAX_FILE {
            let _ = std::fs::remove_file(&part);
            bail!("That file is larger than {} MB", MAX_FILE / 1_048_576);
        }
        #[cfg(unix)]
        std::fs::set_permissions(&part, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        std::fs::rename(&part, to)?;
        Ok(())
    }

    /// Slack gives a one-time address for this, which needs no sign-in.
    pub async fn upload(&self, url: &str, data: Vec<u8>) -> Result<(), Fault> {
        // A file that is only uploaded isn't shown to anyone yet.
        let failed = |text: String| Fault::new(text, false);
        if !self.ours(url) {
            return Err(failed("Slack named an unknown place for the file".into()));
        }
        let r = self.http.post(url).header("content-type", "application/octet-stream").body(data).send().await;
        let r = r.map_err(|e| failed(format!("the file couldn't be uploaded: {}", e.without_url())))?;
        if !r.status().is_success() {
            return Err(failed(format!("the file couldn't be uploaded ({})", r.status())));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_only_come_from_slack() {
        let s = Slack::new(Arc::new(Store::open(&crate::store::tests::folder()).unwrap())).unwrap();
        assert!(s.ours("https://files.slack.com/files-pri/T1-F1/a.png") && s.ours("https://files-origin.slack.com/x"));
        for bad in ["http://files.slack.com/a", "https://files.slack.com.evil.org/a", "https://filesslack.com/a", "https://files.slack.com@evil.org/a", "https://evil.org/#.slack.com", "file:///etc/passwd"] {
            assert!(!s.ours(bad), "{bad}");
        }
    }
}
