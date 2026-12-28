//! Slack's own web page, with a sign-in of its own, in a program of its own.
//!
//! There is a window for the user, and a hidden page on the same sign-in that
//! asks Slack what an agent wants to know. The sign-in stays in WebKit: this
//! program never passes on a token or cookie.
use anyhow::{Context, Result, anyhow};
use base64::Engine as _;
use muda::{Menu, PredefinedMenuItem, Submenu};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget};
use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS, EventLoopWindowTargetExtMacOS};
use tao::window::{Window, WindowBuilder, WindowId};
use wry::{BackgroundThrottlingPolicy, NewWindowResponse, PageLoadEvent, WebView, WebViewBuilder, WebViewBuilderExtDarwin, WebViewExtDarwin};

/// The engine it runs in, and who we are: Slack is told that this is KDCode.
const AGENT: &str = concat!("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15 KDCode/", env!("CARGO_PKG_VERSION"));
/// How long the hidden page may take to open.
const OPEN: Duration = Duration::from_secs(20);

/// Slack's address, or a stand-in on this computer for tests.
pub fn base() -> String {
    std::env::var("KD_SLACK_WEB").ok().filter(|b| b.starts_with("http://127.0.0.1:") && !b.contains('@')).unwrap_or("https://app.slack.com/".into())
}

enum Ask {
    Line(Value),
    Ready,
    Answer(Value),
    /// A file's page is there, or its download is done.
    Shown(u64),
    Saved(u64, bool),
    File(u64, Value),
    Quit,
}

fn say(v: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{v}").and_then(|()| out.flush());
}

/// Runs in the hidden page. The token is looked up there and goes nowhere but
/// to Slack.
const TEAMS: &str = r#"(() => {
  const teams = (JSON.parse(localStorage.getItem("localConfig_v2") || "{}").teams) || {};
  return Object.values(teams).filter((t) => t && t.id && t.token).map((t) => ({ id: t.id, name: t.name || t.domain || t.id, url: t.url || "", user: t.user_id || "" }));
})()"#;
const CALL: &str = r#"(async (ask) => {
  const answer = (more) => window.ipc.postMessage(JSON.stringify({ id: ask.id, ...more }));
  try {
    const teams = (JSON.parse(localStorage.getItem("localConfig_v2") || "{}").teams) || {};
    const team = teams[ask.team];
    if (!team || !team.token) return answer({ status: 200, body: { ok: false, error: "not_authed" } });
    const form = new URLSearchParams({ ...ask.args, token: team.token });
    const r = await fetch("/api/" + ask.method, { method: "POST", body: form, credentials: "same-origin", redirect: "error" });
    let body = null;
    try { body = await r.json(); } catch {}
    answer({ status: r.status, retry: Number(r.headers.get("retry-after")) || 0, body });
  } catch (e) { answer({ failed: String(e && e.message || e) }); }
})"#;
/// Runs in the page a file is shown on, where the file may be read.
const TAKE: &str = r#"(async () => {
  try {
    const blob = await (await fetch(location.href, { cache: "force-cache" })).blob();
    const reader = new FileReader();
    reader.onload = () => window.ipc.postMessage(JSON.stringify({ host: location.host, mime: blob.type, data: String(reader.result).split(",")[1] || "" }));
    reader.onerror = () => window.ipc.postMessage(JSON.stringify({ failed: "it couldn't be read" }));
    reader.readAsDataURL(blob);
  } catch (e) { window.ipc.postMessage(JSON.stringify({ failed: String(e && e.message || e) })); }
})()"#;

struct Download {
    page: WebView,
    path: PathBuf,
    asked: bool,
}

struct Host {
    id: [u8; 16],
    base: String,
    events: EventLoopProxy<Ask>,
    /// Never shown. The hidden pages live in it.
    hidden: Window,
    bridge: Option<WebView>,
    opened: Instant,
    ready: bool,
    queue: Vec<Value>,
    files: HashMap<u64, Download>,
    window: Option<(Window, WebView)>,
}

fn data(id: &str) -> Result<[u8; 16]> {
    Ok(*uuid::Uuid::parse_str(id).context("not a window id")?.as_bytes())
}

pub fn run(id: &str) -> Result<()> {
    let id = data(id)?;
    let mut events = EventLoopBuilder::<Ask>::with_user_event().build();
    events.set_activation_policy(ActivationPolicy::Accessory);
    let ask = events.create_proxy();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str(&line) {
                let _ = ask.send_event(Ask::Line(v));
            }
        }
        // The extension is gone.
        let _ = ask.send_event(Ask::Quit);
    });
    let menu = menu()?;
    let hidden = WindowBuilder::new().with_visible(false).build(&events)?;
    let mut host = Host {
        id, base: base(), events: events.create_proxy(), hidden, bridge: None, opened: Instant::now(), ready: false,
        queue: Vec::new(), files: HashMap::new(), window: None,
    };
    let mut started = false;
    events.run(move |event, target, flow| {
        if !started {
            started = true;
            menu.init_for_nsapp();
        }
        match event {
            Event::UserEvent(Ask::Quit) => {
                *flow = ControlFlow::Exit;
                return;
            }
            Event::UserEvent(ask) => host.take(ask, target),
            Event::WindowEvent { event: WindowEvent::CloseRequested, window_id, .. } => host.close(window_id, target),
            _ => {}
        }
        host.patience();
        *flow = if host.queue.is_empty() { ControlFlow::Wait } else { ControlFlow::WaitUntil(Instant::now() + Duration::from_secs(1)) };
    });
}

impl Host {
    fn take(&mut self, ask: Ask, target: &EventLoopWindowTarget<Ask>) {
        match ask {
            Ask::Line(v) => match v["do"].as_str() {
                Some("show") => {
                    if let Err(e) = self.show(v["url"].as_str(), target) {
                        eprintln!("{e:#}");
                    }
                }
                Some("file") => self.fetch(&v),
                _ => {
                    self.queue.push(v);
                    if let Err(e) = self.open() {
                        eprintln!("{e:#}");
                    }
                    self.flush();
                }
            },
            Ask::Ready => {
                self.ready = true;
                self.flush();
            }
            Ask::Answer(v) => say(&v),
            Ask::Shown(id) => {
                if let Some(d) = self.files.get_mut(&id).filter(|d| !d.asked) {
                    d.asked = true;
                    let _ = d.page.evaluate_script(TAKE);
                }
            }
            Ask::Saved(id, fine) => {
                if self.files.remove(&id).is_some() {
                    say(&if fine { json!({ "id": id, "ok": true }) } else { json!({ "id": id, "failed": "the download stopped" }) });
                }
            }
            Ask::File(id, v) => {
                if let Some(d) = self.files.remove(&id) {
                    say(&match keep(&d.path, &v) {
                        Ok(()) => json!({ "id": id, "ok": true }),
                        Err(e) => json!({ "id": id, "failed": e.to_string() }),
                    });
                }
            }
            Ask::Quit => {}
        }
    }

    /// The hidden page: a tiny text file of Slack's, on the address its web app
    /// is on.
    fn open(&mut self) -> Result<()> {
        if self.bridge.is_some() {
            return Ok(());
        }
        (self.ready, self.opened) = (false, Instant::now());
        let (loaded, heard) = (self.events.clone(), self.events.clone());
        let base = self.base.clone();
        let page = WebViewBuilder::new()
            .with_data_store_identifier(self.id)
            .with_user_agent(AGENT)
            .with_background_throttling(BackgroundThrottlingPolicy::Disabled)
            .with_url(format!("{base}robots.txt"))
            .with_navigation_handler(move |url| url.starts_with(&base))
            .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
            .with_on_page_load_handler(move |event, _| {
                if matches!(event, PageLoadEvent::Finished) {
                    let _ = loaded.send_event(Ask::Ready);
                }
            })
            .with_ipc_handler(move |r| {
                if let Ok(v) = serde_json::from_str(r.body()) {
                    let _ = heard.send_event(Ask::Answer(v));
                }
            })
            .build_as_child(&self.hidden)
            .map_err(|e| anyhow!("the hidden page couldn't be made: {e}"))?;
        self.bridge = Some(page);
        Ok(())
    }

    fn flush(&mut self) {
        let Some(page) = self.bridge.as_ref().filter(|_| self.ready) else { return };
        for v in self.queue.drain(..) {
            let id = v["id"].clone();
            let failed = if v["do"] == "teams" {
                page.evaluate_script_with_callback(TEAMS, move |found| say(&json!({ "id": id, "teams": serde_json::from_str::<Value>(&found).unwrap_or_default() })))
            } else {
                page.evaluate_script(&format!("{CALL}({v}); 0"))
            };
            if let Err(e) = failed {
                say(&json!({ "id": v["id"], "unsent": e.to_string() }));
            }
        }
    }

    /// Gives up on a page that doesn't open, and starts over next time.
    fn patience(&mut self) {
        if !self.ready && !self.queue.is_empty() && self.opened.elapsed() > OPEN {
            self.bridge = None;
            for v in self.queue.drain(..) {
                say(&json!({ "id": v["id"], "unsent": "Slack's page didn't open. Is this computer online?" }));
            }
        }
    }

    /// Opens a file as a page of its own. What WebKit can show is read from
    /// there, and it downloads the rest.
    fn fetch(&mut self, v: &Value) {
        let (Some(id), Some(url), Some(path)) = (v["id"].as_u64(), v["url"].as_str(), v["path"].as_str()) else { return };
        let path = PathBuf::from(path);
        let (shown, saved, heard, to) = (self.events.clone(), self.events.clone(), self.events.clone(), path.clone());
        let page = WebViewBuilder::new()
            .with_data_store_identifier(self.id)
            .with_user_agent(AGENT)
            .with_background_throttling(BackgroundThrottlingPolicy::Disabled)
            .with_url(url)
            .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
            .with_on_page_load_handler(move |event, _| {
                if matches!(event, PageLoadEvent::Finished) {
                    let _ = shown.send_event(Ask::Shown(id));
                }
            })
            .with_ipc_handler(move |r| {
                let _ = heard.send_event(Ask::File(id, serde_json::from_str(r.body()).unwrap_or_default()));
            })
            .with_download_started_handler(move |_, path| {
                *path = to.clone();
                true
            })
            .with_download_completed_handler(move |_, _, fine| {
                let _ = saved.send_event(Ask::Saved(id, fine));
            })
            .build_as_child(&self.hidden);
        match page {
            Ok(page) => {
                self.files.insert(id, Download { page, path, asked: false });
            }
            Err(e) => say(&json!({ "id": id, "failed": e.to_string() })),
        }
    }

    // ── The window ────────────────────────────────────────────────
    fn show(&mut self, url: Option<&str>, target: &EventLoopWindowTarget<Ask>) -> Result<()> {
        target.set_activation_policy_at_runtime(ActivationPolicy::Regular);
        if let Some((window, page)) = &self.window {
            if let Some(url) = url {
                page.load_url(url)?;
            }
            window.set_minimized(false);
            window.set_focus();
            return Ok(());
        }
        let window = WindowBuilder::new()
            .with_title("Slack")
            .with_inner_size(LogicalSize::new(1240.0, 820.0))
            .with_min_inner_size(LogicalSize::new(560.0, 420.0))
            .build(target)?;
        let events = self.events.clone();
        let page = WebViewBuilder::new()
            .with_data_store_identifier(self.id)
            .with_user_agent(AGENT)
            .with_url(url.unwrap_or(&format!("{}client", self.base)))
            // Signing in leads through whatever a company uses for it, so any web
            // page may open here. Slack's own links open new windows.
            .with_navigation_handler(|url| url.starts_with("https://") || url.starts_with("http://127.0.0.1:") || url.starts_with("blob:https://") || url.starts_with("about:"))
            .with_new_window_req_handler(move |url, _| {
                if is_slack(&url) {
                    // Another of Slack's pages, such as a second workspace.
                    let _ = events.send_event(Ask::Line(json!({ "do": "show", "url": url })));
                } else {
                    outside(&url);
                }
                NewWindowResponse::Deny
            })
            .with_download_started_handler(|_, path| {
                let name = path.file_name().map(PathBuf::from).unwrap_or_else(|| "Slack file".into());
                match std::env::var_os("HOME") {
                    Some(home) => {
                        *path = free(&Path::new(&home).join("Downloads"), &name);
                        true
                    }
                    None => false,
                }
            })
            .build(&window)
            .map_err(|e| anyhow!("the window couldn't be made: {e}"))?;
        window.set_focus();
        self.window = Some((window, page));
        say(&json!({ "window": true }));
        Ok(())
    }

    fn close(&mut self, id: WindowId, target: &EventLoopWindowTarget<Ask>) {
        if self.window.as_ref().is_some_and(|(w, _)| w.id() == id) {
            self.window = None;
            target.set_activation_policy_at_runtime(ActivationPolicy::Accessory);
            say(&json!({ "window": false }));
        }
    }
}

/// Stores a file read from its page.
fn keep(path: &Path, v: &Value) -> Result<()> {
    if let Some(e) = v["failed"].as_str() {
        return Err(anyhow!("{e}"));
    }
    let host = v["host"].as_str().unwrap_or_default();
    if !(host.starts_with("files") && host.ends_with(".slack.com") || host.starts_with("127.0.0.1:")) {
        // Without the right to a file, Slack leads to its sign-in page.
        return Err(anyhow!("Slack doesn't give it out"));
    }
    let bytes = base64::engine::general_purpose::STANDARD.decode(v["data"].as_str().unwrap_or_default())?;
    crate::store::write_private(path, &bytes)
}

fn is_slack(url: &str) -> bool {
    let host = url.strip_prefix("https://").and_then(|r| r.split(['/', '?', '#']).next()).unwrap_or_default();
    host == "slack.com" || (host.ends_with(".slack.com") && !host.contains('@') && !host.starts_with("files"))
}

/// Links go to the user's browser. Anything but a web address is dropped.
fn outside(url: &str) {
    if url.starts_with("https://") || url.starts_with("http://") {
        let _ = std::process::Command::new("/usr/bin/open").arg(url).stdin(std::process::Stdio::null()).status();
    }
}

fn free(folder: &Path, name: &Path) -> PathBuf {
    let stem = name.file_stem().unwrap_or_default().to_string_lossy();
    let ending = name.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (1..)
        .map(|n| folder.join(if n == 1 { format!("{stem}{ending}") } else { format!("{stem} {n}{ending}") }))
        .find(|path| !path.exists())
        .unwrap_or_else(|| folder.join(name))
}

/// Without this menu, copy and paste have no keys.
fn menu() -> Result<Menu> {
    let menu = Menu::new();
    let app = Submenu::new("Slack", true);
    app.append_items(&[&PredefinedMenuItem::hide(None)])?;
    let edit = Submenu::new("Edit", true);
    edit.append_items(&[
        &PredefinedMenuItem::undo(None),
        &PredefinedMenuItem::redo(None),
        &PredefinedMenuItem::separator(),
        &PredefinedMenuItem::cut(None),
        &PredefinedMenuItem::copy(None),
        &PredefinedMenuItem::paste(None),
        &PredefinedMenuItem::select_all(None),
    ])?;
    let window = Submenu::new("Window", true);
    window.append_items(&[&PredefinedMenuItem::minimize(None), &PredefinedMenuItem::close_window(None)])?;
    menu.append_items(&[&app, &edit, &window])?;
    Ok(menu)
}

/// Deletes the sign-in and everything else the pages kept.
pub fn forget(id: &str) -> Result<()> {
    let id = data(id)?;
    let mut events = EventLoopBuilder::<bool>::with_user_event().build();
    events.set_activation_policy(ActivationPolicy::Prohibited);
    // WebKit crashes when it reports back without ever having had a page.
    let window = WindowBuilder::new().with_visible(false).build(&events)?;
    let page = WebViewBuilder::new().with_incognito(true).with_html("").build(&window).map_err(|e| anyhow!("{e}"))?;
    let done = events.create_proxy();
    let start = Instant::now();
    let mut asked = false;
    events.run(move |event, _, flow| {
        *flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(200));
        let _keep = &page;
        if !asked {
            asked = true;
            let done = done.clone();
            WebView::remove_data_store(&id, move |result| {
                let _ = done.send_event(result.is_ok());
            });
        }
        if let Event::UserEvent(ok) = event {
            *flow = ControlFlow::ExitWithCode(i32::from(!ok));
        } else if start.elapsed() > Duration::from_secs(15) {
            *flow = ControlFlow::ExitWithCode(1);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_slack_opens_inside() {
        assert!(is_slack("https://app.slack.com/client/T1/C1") && is_slack("https://slack.com/signin"));
        for url in ["https://slack.com.evil.example/", "https://evilslack.com/", "http://slack.com/", "https://slack.com@evil.example/", "https://files.slack.com/x", "slack://open"] {
            assert!(!is_slack(url), "{url}");
        }
    }
}
