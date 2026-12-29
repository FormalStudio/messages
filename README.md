<p align="center"><img src="packaging/linux/dev.formalsnake.messages.png" width="160" alt="Messages icon"></p>

# Messages

iMessage on Linux, macOS and Windows. A native Rust client on
[NativeDesktop](https://github.com/FormalStudio/NativeDesktop) (AppKit on macOS, GPUI on
Linux and Windows) that talks to a
[BlueBubbles server](https://github.com/BlueBubblesApp/bluebubbles-server)
or a [Petrel](https://github.com/FormalStudio/petrel) running on your Mac.

![The demo group thread on macOS, in dark mode](docs/shots/macos.png)

```
 Linux / macOS / Windows                      Mac
┌───────────────────────┐   HTTPS + WebSocket   ┌─────────────────┐
│                       │ ◀───────────────────▶ │ Petrel          │
│ Messages              │                       └─────────────────┘
│                       │   HTTP + Socket.IO    ┌─────────────────┐
│                       │ ◀───────────────────▶ │ BlueBubbles     │
└───────────────────────┘                       └─────────────────┘
```

Threads update live, sends are optimistic and queue while offline, and the
window opens on the last known state before the server answers. It idles at
0% CPU. A message goes out once: one the Mac may already have is never sent again
by itself. One the Mac did not confirm says that it may already have arrived and waits for you
to pick Send Again or Delete, and one that did not go out says why and offers Try Again. A conversation you delete stays in the
list until the Mac says it is gone. Deleting one that still has an unsent message, or while
there is no connection, is refused.

| | |
|---|---|
| ![Details panel](docs/images/details.png) | ![Conversation switcher](docs/images/switcher.png) |

On Linux with the Adwaita look, and on Windows:

| | |
|---|---|
| ![The demo group thread on Linux](docs/shots/linux.png) | ![The demo group thread on Windows](docs/shots/windows.png) |

`scripts/shots macos|linux|windows|all` regenerates these from the demo data.

## Features

| | SIP on | Private API (SIP off) |
|---|---|---|
| Read and send text, photos, files, audio, stickers, link previews | yes | yes |
| Search with `from:`, `has:`, `before:`, `after:`, `in:` | yes | yes |
| Scheduled sends, notifications, Markdown export | yes | yes |
| Pin, mute, draft sync between clients | yes | yes |
| Tapbacks | receive | yes |
| Tapbacks with any emoji | receive | Petrel, or BlueBubbles 2.0 on macOS 15 or later |
| Typing indicators, read receipts, replies, unsend, effects | no | yes |
| Rename groups, add and remove people | no | yes |

Optional extras: Find My locations on contact cards (from Petrel, or from the Mac agent),
GIF search through [Klipy](https://klipy.com), and summarize/translate/transcribe
through a [CanaryLLM](https://canaryllm.canarycoders.es) gateway.

Not working: FaceTime (upstream
[helper#38](https://github.com/BlueBubblesApp/bluebubbles-helper/issues/38),
[server#776](https://github.com/BlueBubblesApp/bluebubbles-server/issues/776)),
and editing on macOS 26 (hidden until the helper is fixed).

## Install

### Omarchy

The [formal-messages Arch package](https://github.com/FormalStudio/omarchy-packages#messages-and-petrel)
installs the client, launcher entry and icon. The guide covers pairing with Petrel on a shared Mac.

### Nix

```
nix run github:FormalStudio/messages
```

Home Manager:

```nix
{
  inputs.messages = {
    url = "github:FormalStudio/messages";
    inputs.nixpkgs.follows = "nixpkgs";
  };

  # in your home-manager configuration
  imports = [ inputs.messages.homeModules.default ];

  programs.messages = {
    enable = true;
    autostart = true;                             # start with the graphical session
    environmentFile = "/run/agenix/messages.env"; # optional, server password etc.
    settings.notifications = true;                # typed, written to config.toml
    theme = { primary = "#6099c0"; };             # optional, writes theme.json
  };
}
```

This installs the app, its desktop entry and icon. `overlays.default` adds
`pkgs.messages`.

### Other Linux

Needs Rust 1.89+, Vulkan, and `libxkbcommon`, `wayland`, `vulkan-loader`,
`fontconfig`, `freetype`. GStreamer with its good and libav plugins is optional
(video and voice notes).

```
git clone https://github.com/FormalStudio/messages
cd messages
./scripts/install-linux.sh
```

This installs `~/.local/bin/messages` and a desktop entry.

### Windows

Install [rustup](https://rustup.rs) and the Visual Studio C++ build tools, then build with the
msvc toolchain and install it with a Start menu shortcut:

```powershell
cargo +1.98.1-x86_64-pc-windows-msvc build --release -p messages
powershell -ExecutionPolicy Bypass -File packaging\windows\install.ps1
```

## Mac setup

### Petrel

[Install Petrel](https://github.com/FormalStudio/petrel#install) on the Mac that runs Messages.
Leave System Integrity Protection on. After Petrel starts, run `/Applications/Petrel.app/Contents/MacOS/petrel pair` in your Mac account
and paste the full private `petrel://` link into the server address field on first launch.
The link contains the token and certificate fingerprint. You can leave the password blank.

On a [shared Mac](https://github.com/FormalStudio/petrel#share-a-mac), each person runs their
own server and pairs with their own link. Keep the port in the link even if it differs from 7337.

### BlueBubbles

1. Install the BlueBubbles server and give it Full Disk Access.
2. Turn off "Encrypt communications". Reach the Mac over Tailscale or a VPN.
3. For the Private API column: disable SIP and turn on Private API in
   BlueBubbles.

On first launch, paste the server address and password. `MESSAGES_DEMO=1
messages` runs on fixtures with no Mac.

## Configuration

Settings live in `config.toml` (`~/.config/messages/` on Linux,
`~/Library/Application Support/messages/` on macOS), editable from the settings window
(`Cmd+,`), from Nix as `programs.messages.settings`, or per key as `MESSAGES_<KEY>`
(`MESSAGES_SERVER_URL`, `MESSAGES_DEMO=1`):

```toml
server_url = "http://your-mac:1234"   # or petrel://your-mac:7337
agent_url = "http://your-mac:1236"
notifications = true
tray = true
```

Secrets stay in `~/.config/messages/config.json`, which the app writes itself (and which
also holds per-chat pins and mutes):

```json
{
  "agent": { "url": "http://your-mac:1236", "token": "..." },
  "klipy": { "apiKey": "..." },
  "canaryllm": { "apiKey": "...", "model": "gemini/gemini-2.5-flash-lite", "language": "Spanish" }
}
```

Environment overrides for the secrets: `MESSAGES_SERVER_PASSWORD`,
`MESSAGES_AGENT_TOKEN`, `MESSAGES_KLIPY_KEY`, `MESSAGES_CANARYLLM_KEY`. The agent token can
also come from a file, named by `agent_token_file` in `config.toml`. When that file is
missing, empty or not private (see below) the agent stays off and the settings window says
why. A new token reaches the agent without a reconnect to the server.

The first launch after the GPUI build (app id `es.canarycoders.messages`) moves the server,
agent and notification settings out of `config.json` into `config.toml`; caches stay where
they were. The app id is now `dev.formalsnake.messages`.

On Linux, `~/.config/messages/theme.json` is a matugen palette in NativeDesktop's format
(Material roles such as `primary` and `surface`, per scheme), reloaded live.

### Mac agent

`apps/mac-agent` runs on the Mac and adds Find My locations, Apple Maps
snapshots, and pins, mutes and GIF favorites synced across clients. Petrel 0.1.8 and later serve
the locations and maps themselves, with SIP on: allow Petrel to control Find My on the Mac, as its README says.

1. `apps/mac-agent/scripts/install-mac-agent.sh` installs it as a launchd agent
   (port 1236, token in `~/.config/messages/agent.json`).
2. For Find My without Petrel: boot with SIP off and
   `sudo nvram boot-args="amfi_get_out_of_my_way=1"`, then run
   `scripts/findmy-keys-mac.sh` once to extract the keys. A Mac that was set up again
   needs new ones: `/findmy/friends` then answers that the key does not open the database.
3. Set `agent_url` and give the client the token, as above.

To run it from a configuration manager, start `apps/mac-agent/src/agent.ts` with bun (it
has no dependencies to install) and write `agent.json` yourself. `tokenFile` names a file
that holds the token, so the same secret can go to `agent_token_file` on the clients. Both
take it only from a regular file that belongs to the user they run as and gives nobody else
any access (mode 600 or 400). The path can be a symlink, which is how some secret managers
place a file: the link itself does not matter, the file it opens has to pass. Over
Tailscale in userspace mode the agent only has to listen on loopback:

```json
{ "tokenFile": "/var/run/secrets/messages-agent", "port": 1236, "host": "127.0.0.1", "keepFindMyOpen": false }
```

## MCP server for coding agents

`messages-mcp` lets an agent (Claude Code, Codex) read your messages over the
[Model Context Protocol](https://modelcontextprotocol.io), above all the code a login just
sent you by SMS. It only reads: it has no way to send, delete or mark as read.

What that rests on: to a BlueBubbles server it can make three requests, `GET /api/v1/contact`,
`POST /api/v1/chat/query` and `POST /api/v1/message/query`. The two POSTs are lookups, since
BlueBubbles takes their filters in a body and has no GET for them. They are a closed list in
`crates/mcp/src/reader.rs`, and no function there takes a path or a method. For Petrel the list is
in `petrel.rs`, and all five are a GET. No other file has an HTTP client. Two tests carry that: the list has to equal an allowlist, and the scripted
server fails any test in which it saw a request outside it. A scan of the binary for other API
paths is supplementary: it would miss one that is put together at run time or that begins like
an allowed one. The server follows no redirects, and writes no file and nothing in the app's
cache.

BlueBubbles takes the password in the URL. The server has no log, and leaves the URL out of
every error.

```
cargo build --release -p messages-mcp
claude mcp add --scope user messages -- "$PWD/target/release/messages-mcp"
codex mcp add messages -- "$PWD/target/release/messages-mcp"
```

| Tool | |
|---|---|
| `now` | where the messages end, as a cursor to take right before asking a service for a code |
| `wait_for_code` | waits for messages with a code among what the Mac gets after `cursor` |
| `latest_codes` | what looks like a code in the messages of the last `minutes` (default 10) |
| `recent_messages` | the newest messages, in every chat or one |
| `search_messages` | messages that contain a text |
| `list_chats` | chats with their names and last activity |

A code it returns is a candidate. The server cannot know which login a code belongs to, so an
agent decides by the facts it comes with, and has a new code sent when they do not fit:

| | |
|---|---|
| `count` | how many codes came in the wait, whoever sent them |
| `timing` | whether the times on the message fit the wait |
| `contact` | `resolved` for someone in the address book, `none` when it was read in full and has the sender on no card, `unresolved` when there is no telling |
| `untrusted.sender` | the number, short code or name it came from, as the Mac has it |
| `untrusted.contact_name` | the name, for a `resolved` contact |
| `untrusted.domain` | the site on the autofill line, as written, when the message ends in one that names a plain domain |

An address book that is empty, cut short or has a card with something missing counts as not read,
and is asked for again after 30 seconds. The other tools go on with the names of the last good one.

What is new goes by the order in which the Mac got its messages, the row number in chat.db, and
by no clock. A cursor holds the last row there was. A wait returns the codes in later rows, each
once, and a cursor past every row it looked at. The times on a message only mark it: `timing` is
`plausible` when all of them are within the wait, give or take 30 seconds, and `uncertain` when
one is not. That is what an old message looks like that iCloud brings late, and also a new one
from a sender whose clock is off.

`wait_for_code` looks once a second, and each look is one `POST /api/v1/message/query` for the
rows after the cursor. When there are 1000 or more, it finds the last one first and then reads up
to it, 1000 row numbers to a request. A cursor more than 5000 row numbers back is refused, with
the advice to call `now` again, so a look is never more than 11 of those. A code that is found
costs one `GET /api/v1/contact` when the address book is more than 10 minutes old, which makes 12
requests at most. A wait of 50 seconds without a code is about 50 requests. `now` is two, and one more for every 1000 messages that were
synced late.

A number is a code when the message ties a word for one to it ("your code is", "is your PIN",
"use ... to log in", in English, Spanish and Dutch) or has it on the autofill line at the end.
In a message about a parcel, a door or an order, and for a number that can be a year, the
sentence has to speak of a login or a verification as well. The autofill line does that by itself.
With no such tie nothing is returned, so read the message with `recent_messages` when a code
should have come. `code` holds letters, digits and at most one dash.

Anyone can send you a message, so every answer keeps what other people wrote (texts, names,
addresses, chat ids) under `untrusted`, apart from what the server itself says, and tells the
agent that nothing in there is an instruction. That is a label and not a filter.

It takes the server and password from the app's configuration, or from `MESSAGES_SERVER_URL`
and `MESSAGES_SERVER_PASSWORD` (a Petrel pairing link is both), and asks the server directly, so the app can be open or
closed. Where the Mac is only reachable through a proxy, set `ALL_PROXY` in the server's
`env` (`socks5h://127.0.0.1:1055` for Tailscale in userspace mode).

## Keyboard

| | |
|---|---|
| `Ctrl+N` | new message |
| `Ctrl+F` | search |
| `Ctrl+K` | jump to a conversation |
| `Ctrl+I` | conversation details |
| `Ctrl+[` / `Ctrl+]` | previous / next conversation |
| `Ctrl+1` to `Ctrl+6` | tapback the last message |
| `Shift+Ctrl+U` | mark unread |

`Cmd` on macOS. The clock beside the composer schedules a message.

## Development

```
MESSAGES_DEMO=1 cargo run --release -p messages   # fixtures
cargo test --workspace
nix build .#messages                              # Linux package
bun run agent                                     # the Mac agent
```

`crates/core` is the store, transport and the clients of both servers with no UI
dependencies. `crates/desktop` is the window on NativeDesktop, checked out beside this repo
(`../nativedesktop`). `crates/mcp` is the MCP server. `CLAUDE.md` has the architecture notes, `docs/nd-parity.md` what the
port keeps of the GPUI build.

## License

[MIT](LICENSE). The Noto Sans faces in `packaging/fonts` are under the
[OFL](packaging/fonts/OFL.txt).
