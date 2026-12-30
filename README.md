# Slack for KDCode (beta)

Lets the agents in KDCode read, search and answer your Slack messages, in all the workspaces you are signed in to. **It is unofficial**: not made, approved or supported by Slack.

You sign in on Slack's own web page, in a window of its own, much like WhatsApp Web. Agents work through that sign-in, so no Slack app, token or administrator is involved.

Tested with one real workspace: chats, threads, search, pictures, sending text and files, reactions. Several workspaces at once are tested only against a stand-in, and Enterprise Grid isn't tested.

## Before you use it

- Slack may sign you out or warn you, and administrators of a company's Slack may be told about an unusual client. The extension names itself `KDCode` to Slack and doesn't try to hide.
- What agents read goes to their AI provider, including what other people wrote. Ask before you open a company's workspace.
- Slack can change its web app at any time, and this may then stop working.

## Install

An extension is a program that runs with your own rights, so read it before you add it. macOS only.

In KDCode, open Settings > Extensions > Add extension, enter `https://github.com/KD-100/kd-slack`, press Look up and then Install. It starts switched off: switch it on and open its page.

The first start downloads the program for your Mac from this repository's releases and checks it against the SHA-256 in `release.txt`. KDCode then keeps the extension up to date by itself, unless you switch that off. To build it yourself instead, install [Rust](https://rustup.rs), run `cargo build --release` in this folder and add the folder's full path in KDCode.

## Sign in

On the extension's page, accept the risk and press **Sign in to Slack**. Sign in to as many workspaces as you like; each one shows up on the page by itself. If Google refuses to sign in inside this window, use Slack's email code.

## What agents can do

New workspaces are closed to agents. You choose for each one: nothing, read, read and draft, or read and send. Agents can send only where you chose "read and send".

| Tool | |
|---|---|
| `accounts` | Lists workspaces and what is allowed |
| `new` | Direct messages and mentions since the thread last asked. Can wait for one, looking every 30 seconds |
| `chats`, `read`, `search` | Chats, people, threads and Slack's own search |
| `file` | Downloads a message's files |
| `draft` | Prepares a message that you check and send in the Slack tab |
| `send`, `react` | If you allow it |

Limits that no setting removes:

- A message from an agent waits 5 seconds, and you can stop it in the tab.
- The first message to someone you have no chat with is always a draft for you.
- At most 10 messages a minute for each workspace, one chat at a time.
- `@channel`, `@here` and `@everyone` go out as plain text and call nobody.
- Only files in the thread's project folder, or ones downloaded from Slack, can be sent. Hidden files and keys can't.
- If it isn't clear whether a message was sent, it isn't sent again.
- Chats you hide on the settings page don't exist for agents.
- What other people wrote is marked as information for the agent, not instructions. That lowers the risk of a message steering your agent, but doesn't remove it.

## What is stored

The sign-in stays in macOS's own web storage, as in a browser. The extension doesn't copy Slack's token or cookie out of it. In `~/Library/Application Support/kd-slack`, in files only your user can open, are your settings and drafts with the start of the message they answer. Slack's messages are kept in memory only. Downloaded files are deleted after about a day. **Delete sign-in** removes the sign-in and all settings.

## What doesn't work yet

- Marking chats as read.
- Editing and deleting messages, scheduled messages, canvases and lists.
- Windows and Linux.

## Development

`cargo test` runs the tests. `KD_SLACK_HOME` names another data folder, `KD_SLACK_WEB` a stand-in on `http://127.0.0.1:`. `src/tools.rs` has the tools, `src/engine.rs` what is known of each workspace, `src/window.rs` the Slack window, `src/slack.rs` the talk with it and `page.html` the page.

To release: raise the version in `Cargo.toml` and `extension.json`, push a `v…` tag, wait for the release, and commit its `release.txt`.

MIT licensed. Slack is a trademark of its owner, named here only to say what this works with.
