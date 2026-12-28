//! What is kept on this computer: workspaces with their settings, and
//! drafts. One small file. Slack's messages are never written to it, and the
//! sign-in stays with WebKit.
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Everything the extension keeps is for the user's eyes only.
pub fn private_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path).with_context(|| format!("can't make {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.write_all(data)?;
    file.sync_all()?;
    Ok(())
}

/// One workspace the user is signed in to in the Slack window.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Account {
    /// Slack's own id of the workspace
    pub id: String,
    pub label: String,
    pub team: String,
    pub user_id: String,
    /// Such as https://acme.slack.com/
    pub url: String,
    pub signed_in: bool,
    /// none, read, draft or send
    pub access: String,
    /// Ids of the chats agents can't see
    pub hidden: Vec<String>,
}

impl Account {
    pub fn may_read(&self) -> bool {
        self.access != "none"
    }
    pub fn may_draft(&self) -> bool {
        self.access == "draft" || self.access == "send"
    }
    pub fn may_send(&self) -> bool {
        self.access == "send"
    }
    pub fn hides(&self, chat: &str) -> bool {
        self.hidden.iter().any(|h| h == chat)
    }
}

/// A message on its way: a draft, or one being sent.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Letter {
    pub account: String,
    /// A chat's id, or a person's when there is no chat with them yet
    pub chat: String,
    pub chat_name: String,
    pub text: String,
    /// A copy of ours, so it is still what it was when the user saw it
    pub file: Option<PathBuf>,
    pub file_name: String,
    /// The first message of the thread it goes into, or empty
    pub thread: String,
    /// The start of the message it answers
    pub quote: String,
    /// People outside the user's organization can read it
    pub outside: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Draft {
    pub id: u64,
    pub made: i64,
    pub letter: Letter,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Data {
    /// Which warning the user accepted, and when
    accepted: i64,
    accepted_at: i64,
    /// Names the storage WebKit keeps the sign-in in
    window: String,
    accounts: Vec<Account>,
    drafts: Vec<Draft>,
    next_draft: u64,
    /// Up to when each thread was told what is new
    cursors: BTreeMap<String, i64>,
}

pub struct Store {
    data: Mutex<Data>,
    pub home: PathBuf,
    bell: watch::Sender<u64>,
}

impl Store {
    pub fn open(home: &Path) -> Result<Self> {
        for folder in [home.to_path_buf(), home.join("files"), home.join("outbox")] {
            private_dir(&folder)?;
        }
        let path = home.join("slack.json");
        let data = match std::fs::read(&path) {
            Ok(text) => serde_json::from_slice(&text).with_context(|| format!("{} is damaged", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Data::default(),
            Err(e) => return Err(e).with_context(|| format!("can't read {}", path.display())),
        };
        Ok(Self { data: Mutex::new(data), home: home.to_path_buf(), bell: watch::channel(1).0 })
    }

    /// Something a page or a waiting agent may want to know about.
    pub fn changed(&self) {
        self.bell.send_modify(|n| *n += 1);
    }
    pub fn listen(&self) -> watch::Receiver<u64> {
        self.bell.subscribe()
    }

    fn write<T>(&self, work: impl FnOnce(&mut Data) -> Result<T>) -> Result<T> {
        let mut data = lock(&self.data);
        let result = work(&mut data)?;
        // Whole or not at all, should the computer stop in between.
        let part = self.home.join("slack.json.new");
        write_private(&part, &serde_json::to_vec_pretty(&*data)?)?;
        std::fs::rename(&part, self.home.join("slack.json"))?;
        Ok(result)
    }

    pub fn accounts(&self) -> Vec<Account> {
        lock(&self.data).accounts.clone()
    }
    pub fn account(&self, id: &str) -> Result<Account> {
        lock(&self.data).accounts.iter().find(|a| a.id == id).cloned().context("That account isn't here any more")
    }
    /// Takes over which workspaces the user is signed in to. New ones start
    /// closed to agents, and ones that are gone keep their settings.
    pub fn sync(&self, found: &[Account]) -> Result<()> {
        let mut now = self.accounts();
        for a in &mut now {
            a.signed_in = false;
        }
        for new in found {
            if let Some(old) = now.iter_mut().find(|a| a.id == new.id) {
                if old.user_id != new.user_id {
                    // Somebody else's sign-in doesn't inherit what this one allowed.
                    old.access = "none".into();
                }
                (old.team, old.user_id, old.url, old.signed_in) = (new.team.clone(), new.user_id.clone(), new.url.clone(), true);
                continue;
            }
            let mut new = Account { signed_in: true, access: "none".into(), ..new.clone() };
            let mut n = 2;
            while now.iter().any(|a| a.label.eq_ignore_ascii_case(&new.label)) {
                new.label = format!("{} {n}", new.team);
                n += 1;
            }
            now.push(new);
        }
        let same = serde_json::to_string(&now)? == serde_json::to_string(&self.accounts())?;
        if !same {
            self.write(|d| {
                d.accounts = now;
                Ok(())
            })?;
            self.changed();
        }
        Ok(())
    }
    pub fn accepted(&self) -> (i64, i64) {
        let d = lock(&self.data);
        (d.accepted, d.accepted_at)
    }
    pub fn accept(&self, version: i64) -> Result<()> {
        self.write(|d| {
            (d.accepted, d.accepted_at) = (version, now());
            Ok(())
        })?;
        self.changed();
        Ok(())
    }
    pub fn window(&self) -> Result<String> {
        self.write(|d| {
            if d.window.is_empty() {
                d.window = uuid::Uuid::new_v4().to_string();
            }
            Ok(d.window.clone())
        })
    }
    /// Back to the beginning.
    pub fn clear(&self) -> Result<()> {
        for a in self.accounts() {
            self.remove_account(&a.id)?;
        }
        self.write(|d| {
            *d = Data::default();
            Ok(())
        })?;
        self.changed();
        Ok(())
    }
    /// Changes one setting, if the value is one it can have.
    pub fn set(&self, account: &str, key: &str, value: &str) -> Result<()> {
        let value = value.trim();
        self.write(|d| {
            let taken = d.accounts.iter().any(|a| a.id != account && a.label.eq_ignore_ascii_case(value));
            let a = d.accounts.iter_mut().find(|a| a.id == account).context("That account isn't here any more")?;
            match key {
                "access" if ["none", "read", "draft", "send"].contains(&value) => a.access = value.into(),
                "label" if !value.is_empty() && value.chars().count() <= 40 && !taken => a.label = value.into(),
                _ => bail!("{key} can't be “{value}”"),
            }
            Ok(())
        })?;
        self.changed();
        Ok(())
    }
    pub fn hide(&self, account: &str, chat: &str, hidden: bool) -> Result<()> {
        self.write(|d| {
            let a = d.accounts.iter_mut().find(|a| a.id == account).context("That account isn't here any more")?;
            a.hidden.retain(|h| h != chat);
            if hidden {
                a.hidden.push(chat.into());
            }
            Ok(())
        })?;
        self.changed();
        Ok(())
    }
    pub fn remove_account(&self, account: &str) -> Result<()> {
        let files = self.write(|d| {
            let files: Vec<_> = d.drafts.iter().filter(|x| x.letter.account == account).filter_map(|x| x.letter.file.clone()).collect();
            d.accounts.retain(|a| a.id != account);
            d.drafts.retain(|x| x.letter.account != account);
            d.cursors.retain(|key, _| key.split('|').nth(1) != Some(account));
            Ok(files)
        })?;
        for file in files {
            let _ = std::fs::remove_file(file);
        }
        let _ = std::fs::remove_dir_all(self.home.join("files").join(account));
        self.changed();
        Ok(())
    }

    pub fn cursor(&self, key: &str) -> Option<i64> {
        lock(&self.data).cursors.get(key).copied()
    }
    pub fn set_cursor(&self, key: &str, at: i64) -> Result<()> {
        self.write(|d| {
            d.cursors.retain(|_, t| *t > now() - 30 * 86_400);
            d.cursors.insert(key.into(), at);
            Ok(())
        })
    }

    pub fn add_draft(&self, letter: &Letter) -> Result<u64> {
        let id = self.write(|d| {
            d.next_draft += 1;
            d.drafts.push(Draft { id: d.next_draft, made: now(), letter: letter.clone() });
            Ok(d.next_draft)
        })?;
        self.changed();
        Ok(id)
    }
    pub fn drafts(&self) -> Vec<Draft> {
        lock(&self.data).drafts.clone()
    }
    /// Takes a draft out, so it can't be sent twice.
    pub fn take_draft(&self, id: u64) -> Result<Letter> {
        let letter = self.write(|d| {
            let at = d.drafts.iter().position(|x| x.id == id).context("That draft is gone")?;
            Ok(d.drafts.remove(at).letter)
        })?;
        self.changed();
        Ok(letter)
    }

    /// Deletes downloads after a day, and copies of files whose message was never
    /// sent and has no draft.
    pub fn tidy(&self, outbox: bool) {
        let entries = |path: PathBuf| std::fs::read_dir(path).into_iter().flatten().flatten();
        for file in entries(self.home.join("files")).flat_map(|folder| entries(folder.path())) {
            let old = file.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|age| age.as_secs() > 86_400));
            if old {
                let _ = std::fs::remove_file(file.path());
            }
        }
        if outbox {
            let kept: Vec<PathBuf> = self.drafts().into_iter().filter_map(|d| d.letter.file).collect();
            for file in entries(self.home.join("outbox")).filter(|f| !kept.contains(&f.path())) {
                let _ = std::fs::remove_file(file.path());
            }
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn someone(team: &str) -> Account {
        Account { id: format!("T{team}"), label: team.into(), team: team.into(), user_id: "UME".into(), url: format!("https://{}.slack.com/", team.to_lowercase()), ..Account::default() }
    }
    pub fn folder() -> PathBuf {
        std::env::temp_dir().join(format!("kd-slack-{}", uuid::Uuid::new_v4()))
    }

    #[test]
    fn twenty_workspaces_come_and_go() {
        let home = folder();
        let s = Store::open(&home).unwrap();
        let all: Vec<_> = (0..20).map(|n| someone(&format!("Team{n}"))).collect();
        s.sync(&all).unwrap();
        assert!(s.accounts().iter().all(|a| a.access == "none"), "closed until the user says otherwise");
        s.set("TTeam3", "access", "send").unwrap();
        s.sync(&all[..3]).unwrap();
        assert_eq!(s.accounts().iter().filter(|a| a.signed_in).count(), 3);
        s.sync(&all).unwrap();
        let s = Store::open(&home).unwrap();
        assert_eq!((s.accounts().len(), s.accounts()[3].access.as_str()), (20, "send"));
        let mut other = all.clone();
        other[3].user_id = "UELSE".into();
        s.sync(&other).unwrap();
        assert_eq!(s.accounts()[3].access, "none", "another person's sign-in starts closed");
    }

    #[test]
    fn removing_an_account_takes_everything_of_it() {
        let home = folder();
        let s = Store::open(&home).unwrap();
        s.sync(&[someone("One")]).unwrap();
        s.add_draft(&Letter { account: "TOne".into(), text: "zanzibar".into(), ..Letter::default() }).unwrap();
        s.set_cursor("t|TOne|direct", now()).unwrap();
        s.remove_account("TOne").unwrap();
        let left = std::fs::read_to_string(home.join("slack.json")).unwrap();
        assert!(!left.contains("zanzibar") && !left.contains("TOne"), "{left}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(home.join("slack.json")).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn a_damaged_file_is_not_overwritten() {
        let home = folder();
        Store::open(&home).unwrap();
        std::fs::write(home.join("slack.json"), "{oops").unwrap();
        assert!(Store::open(&home).is_err());
        assert_eq!(std::fs::read_to_string(home.join("slack.json")).unwrap(), "{oops");
    }
}
