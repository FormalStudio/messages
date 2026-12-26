# Messages

iMessage client for Linux. The Mac is the gateway: the open-source BlueBubbles
server (Apache-2.0) reads chat.db, drives Messages.app, and with SIP disabled
injects its helper into Messages.app for the Private API. Petrel
(`FormalStudio/petrel`, Rust) is the server that takes its place. This repo is the
client side only, and talks to either: a `petrel://` address picks Petrel.

## Layout

Cargo workspace for the client, Bun for the Mac agent.

- `crates/core` (`messages-core`): everything that is not pixels, no GPUI.
  Model types (`model.rs`), the `Transport` trait (`transport.rs`), the
  BlueBubbles implementation (`bluebubbles/client.rs`, `map.rs`, and
  `socket.rs`, a socket.io v4 client on tokio-tungstenite and rustls, since
  `rust_socketio` needs OpenSSL), the Petrel one (`petrel/`, on the types of
  `petrel-proto`, with a small server for tests in `fake.rs`), fixtures (`demo.rs`), the store
  (`store.rs`), config, formatting, notifications, clipboard, URL opening.
  Everything that does I/O runs on tokio.
- `crates/desktop` (binary `messages`): the window on NativeDesktop (`nd`, AppKit on
  macOS, GPUI on Linux), a path dependency on `../nativedesktop` until it is published.
  `root.rs` is the window and every command, one file per screen beside it; `bridge.rs` is
  the only piece that turns store events into view notifies; `rt.rs` runs core futures on
  tokio and hands results back through `nd::system::spawn`.
- `crates/mcp` (binary `messages-mcp`): an MCP server over stdio that lets agents read
  messages and wait for a verification code. It may never change anything: `reader.rs` and
  `petrel.rs` are its only HTTP clients and each takes a closed list of routes (`Route`), it uses the core's types and
  mapping but not its `Transport` or store, and it opens no file of the app's cache, since the
  core's client writes photos there. `tests/stdio.rs` holds it to that: its scripted server
  fails any test that asks for another route. The password is in the URL, so no error may
  carry one. What counts as a code is `codes.rs`: add a made-up message in the shape of the one
  that was read wrong to the table in `tests/codes.rs`.
- `apps/mac-agent` (`@messages/mac-agent`): TypeScript, runs on the Mac.

The seam is `MessagesStore`: the UI calls its methods and reads state under a
short `RwLock` guard; every change sends a narrow `StoreEvent` (`Chat(guid)`,
`Thread(guid)`, `Message{..}`, `Typing(guid)`, `Draft(guid)`, ...) on a
broadcast channel, and `bridge.rs` notifies only the entities watching that
topic. The store's locks have one order, `state` before `private` and
`directory` (`locks.rs`); a debug build panics where code breaks it. Nothing in the UI talks to the transport directly except search and
FaceTime, which own no state. `docs/rust-architecture.md` has the threading
model and the measured performance budget; `docs/rust-parity.md` is the
checklist the client was held to against the TS client it replaced.

## Why a store and a reconcile loop

BlueBubbles' own client shows stale threads until you switch chats. Here every
socket event lands in one in-memory store, sends are optimistic with a temp
guid that the server echo replaces, and `store.reconcile()` re-reads the chat
list, the address book, messages stored since the last pass, and the open
thread every 30s and after every reconnect. The UI never refetches on
navigation.

Between passes `look_for_rows` asks every 5s for the rows stored since the cursor, and
for the chats of those rows that are not here yet. BlueBubbles sends no event for
a row that reached chat.db more than 30s after its own date, so for a message
Apple delivered late this is the only way in. The notification of a row
whose chat is not here yet waits in memory for that chat: a restart in between
drops it, and the message itself still appears.

"Since" is a row number of the Mac's message table (`AppState::cursor`), never a
date: iCloud stores messages with their own old date hours or days later, and a
date moves past them. `AppState::reach` says per paged thread how far back it
holds everything up to the cursor; paging goes on from there, never from the
oldest row on screen, which can be an old send that was not confirmed. When the table is a new one, or more than `REPAGE_ROWS` came in or
changed, every thread is marked as never paged and read again (`repage_all`, once per
burst of changes: `Private.changes_repaged`, after which dates still to come, from a
clock that runs ahead, are asked for once they have),
and so are the group photos. A page and the sweep can cross: rows the sweep
finds for a thread whose page is in flight are held in `Private.paging` and
join it, and a page asked for before a `repage_all` is thrown away. Both are
decided under the state's write lock (`PageRequest::commit`, `apply_swept`).
`before` is a date and many rows can share one, so `page_before` asks for the
boundary again and pages on by offset until it is past it. An attachment can arrive long
after its message without moving any date the sweep asks about, so every pass
reads loaded messages that are `attachment_pending` again by guid: at most
`PENDING_BUDGET` of them, the open conversation first, each half as often every
time it comes back unchanged. A batch the server refuses does not hold up the rest,
and one that never left counts for nothing. What is worth a
notification (`StoreEvent::Incoming`) is decided by how a message got here
(`Arrival`), not by whether its row is new: rows come and go. The first page of a
thread is history and announces nothing, and neither does a row that is read again or
only changed (`updated-message` on the socket is `Arrival::Changed`); the socket and the
sweep of new rows announce, each guid once and never one the run before had
(`Private.announced`, whose `before` is every guid in the cache at launch). News from a chat
that is not in the list yet waits in `Private.unplaced` until it is. Names are not part of a
row either: `ContactIndex` (`contacts.rs`) labels rows as they enter the store
and labels them all again when the address book changed. A card's number without a
country code that two people in the chats could have names neither of them
(`ContactIndex::contested`). An address on several cards shows one name, as in
Messages ("Ana", never "Ana or Ben"): here the first in order, with a photo only from a card
of that name. It is owned by neither, so no conversation is merged, also when the cards share a name.
Grouping goes by the same lookup.

All of that is for a server with a `Transport::table()`, which is BlueBubbles. Petrel has a
stream instead (`petrel/stream.rs`), and with it nothing is polled:

- `AppState::stream` is the last event the state accounts for, `epoch` and `seq`, and is saved
  with the state cache. A connection goes on from there, so what happened during a dropped
  connection, a night asleep or a quit comes as events, in order, with `replayed` set.
- Without such a point, or when the server no longer has the events after it (a new epoch, or a
  journal that was cut), one `/v1/sync` replaces the chat list (`replace_all`), and the threads
  are paged again when they are opened. What was missed then is marked unread and not announced.
- A message arrives as `Arrival::Stored`, whatever its date. It is news up to `LATE_NEWS_MS`
  after that date, and in its own place in the thread. One from while this was away
  (`Arrival::Replayed`) is news only when it reached the Mac in the last `MISSED_NEWS_MS`, and
  waits for `CaughtUp`, since a later event can say that it was read.
- An event that cannot be read starts over with a sync: skipping it would leave a hole nobody sees.
- A stream that is silent for 45 s by the wall clock is dead: the server pings every 20 s.

What the server says it cannot do (`Info.features`, and a `features` event when that changes) is
`ServerInfo::features`, and `capabilities_for` hands that on instead of deriving it. The settings
window lists what is off with the server's reasons. `AppleLink` is the Mac's own connection to
Apple, and shows in the footer while the server itself is there.

chat.db keeps one chat per address, so one person can be two rows. The store
folds one-to-one chats that share a contact (or an address) into one
conversation (`conversations.rs`): the most recently active chat is the
primary the sidebar lists and sends go to, `state.primary_of` and
`state.merged` map the rest, and the `conversation_*` helpers give the UI the
merged thread, unread and typing state. Message actions use the message's own
`chatGuid`; conversation state (drafts, replying, editing) keys on the primary.

Sends go through an outbox in the store: one at a time and in order within a
chat, queued while the connection is down. The queue is part of the state cache and
synced to disk the moment it changes, not with the debounce of the rest. Each send is
in one `SendState`:

- `Queued`: no byte of it left this machine.
- `Attempted`: the server may have it. On disk, with the time the server gives up on it
  too, before the server is looked at and before the POST. The server can only name
  it once the request was handed to the transport (`OutboxItem::confirmable`).
- `Unconfirmed`: that time is up and nothing said what became of it.
- `Failed`: `attempted: true` when the server refused it, `false` when it never left.

The last two keep their row, and their chat its place in the list, until the user picks Try
Again or Delete. Nothing that may have left, and nothing that failed, is sent again or
deleted on the Mac without a click: when it is not certain what became of it, the app stops
and shows it. A confirmed send
leaves the outbox, and only the server confirms one: in the answer to the POST, or with
our temp guid on a message from the socket. A message that says the same can be another
device's, so it gets a row of its own and settles nothing. What names a send that never
left is about another message, and settles nothing either.

What happens in every state (`-` is nothing, "waits" is `Attempted` until its deadline).
The last column names the test in `store.rs`: in `mod table`, which takes a send in every
state through it, or else in `mod sending` (s, a fake transport) or `mod outbox` (o, over
HTTP, with a cache on disk).

| Event | Queued | Attempted | Unconfirmed, or refused | Failed, never left | Test |
| --- | --- | --- | --- | --- | --- |
| Answer with a message | - | confirmed | - | - | `an_answer_with_a_message_while_offline` |
| Answer that names another send | keeps its place | waits; the one it names is confirmed | the one it names is confirmed | - | `an_answer_that_names_another_send` |
| Answer with a message another send has | - | waits | - | - | `an_answer_with_a_message_another_send_has` |
| Refusal | - | Failed | - | - | s `fails_a_send_the_server_refused_...` |
| Lost or unreadable answer, redirect, timeout, "already queued" | - | waits | - | - | s `a_send_that_may_have_arrived_...`, o `a_send_answered_with_a_redirect_...` |
| Connection for the POST never made | - | Failed, never left | - | - | s `a_request_that_never_left_...` |
| File hangs, is gone or is over 250 MB | Failed, never left, after two minutes at most; later sends in its chat, and attachments in every other, wait that long | - | - | - | o `a_file_that_hangs_...`, `a_file_that_is_gone_...` |
| Echo with our temp guid | a row of its own | confirmed | confirmed | a row of its own | `an_echo_with_our_temp_guid` |
| Echo without it | a row of its own | same | same | same | `an_echo_without_it` |
| Online | sent, once the server looks the same | - | - | - | `the_connection_comes_back` |
| Connection drops | stays, also while the attempt is written down | waits | - | - | s `a_send_whose_connection_goes_...`, `a_send_runs_out_of_time_...` |
| The server looks like another Mac or account, names no account, or does not answer | Failed, never left | waits | - | - | `another_mac_or_account_...`, s `a_server_that_looks_different_...` |
| Another address, password, version, host name or agent | sent | waits | - | - | o `a_new_address_...`, `another_agent` |
| Deadline | - | Unconfirmed | - | - | `the_deadline` |
| Clock turned | - | the full time again at most | - | - | `a_clock_that_was_turned` |
| Disk refuses the write | Failed, never left | what became of it is written later | same | same | o `nothing_is_sent_when_...`, `a_disk_that_refuses_...` |
| Crash | Queued | waits | same | same | `a_crash_and_the_launch_after_it` |
| Quit | Queued | five seconds for the answer, then waits | same | same | `a_quit_and_the_launch_after_it` |
| Launch finds a cached message with its temp guid | Queued | confirmed | confirmed | same | `a_launch_that_finds_...` |
| State file damaged around it | same | waits | same | same | `a_state_file_that_is_damaged_...`, o `a_recovery_cut_short_...` |
| Try Again, or Send Again for one that is not confirmed | - | - | a new send, for the server that is there now | same | `try_again_and_delete`, s `another_try_goes_once_...` |
| Delete | - | - | gone once that is on disk; stays, with an error, when the disk refuses | same | `try_again_and_delete`, o `a_deletion_the_disk_refuses_...` |
| Its chat is deleted here | refused, nothing is asked | same | same | same | `a_deleted_chat` |
| Its chat is not on this Mac | stays listed | same | same | same | `a_chat_that_leaves_...`, s `a_chat_with_a_send_in_it_...` |

Petrel keeps every send by our temp guid, so there a lost answer is not the end of it:
`ask_outcomes` asks `GET /v1/sends/{id}` for each send that is attempted or not confirmed, when the
connection is back and while it waits. Nothing is ever sent again for it. The tests are in
`petrel/tests.rs`.

| What Petrel says of a send | Attempted or Unconfirmed | Test |
| --- | --- | --- |
| Sent, in an answer or on the stream | confirmed | `a_lost_answer_is_asked_about_...`, `a_slow_send_ends_over_the_stream` |
| Queued, or handed to Messages | waits | `a_slow_send_ends_over_the_stream` |
| Failed, and it did not reach anyone | Failed | `a_slow_send_ends_over_the_stream` |
| Failed, and it may have | Unconfirmed | `a_slow_send_ends_over_the_stream` |
| Never heard of it | the id is closed with a `DELETE`, so that a request still under way does nothing, and then Failed | `a_send_that_never_arrived_...` |
| The same, of a send written 25 days ago or more | waits, then Unconfirmed: Petrel forgets a send that is over after 30 days, so nothing is closed either | `a_send_from_long_ago_...` |
| The same, from another journal (`epoch`) than the send was attempted under | waits, then Unconfirmed: the record can be lost and the message sent | `a_new_journal_cannot_say_...` |

Deleting a chat is one DELETE for one click, while there is a connection. The chat goes from
the list, and from the disk before anything else happens, once the server says that it did.
After a refusal, a lost answer, a quit or a crash it stays, nothing asks again, and the next
list from the server decides. What is written in it meanwhile waits for the answer.

`Unsent` is the one error that proves nothing left, so it is only what a request on a
connection of its own says when that connection was not made: sends and deletions have a
client that follows no redirect, reuses no connection and repeats nothing (`single_use_client`).
The reads that look at the server use it too.
Nothing in a thread tells mine from another device's, so there is no lookup after a lost
answer. An attachment is read into memory, and a large GIF shrunk, on a task beside the
queue (`prepare`, `Transport::prepare_attachment`), one file at a time over all chats, and the
next one once that is sent: the queue itself reads no file of the user's. `flush_outbox` sends and runs only while there is a connection; `watch_deadlines`
ends what ran out of time and needs none.

A new message starts its conversation with the text alone: `create_chat` knows of no files, and
`NewChat` hands them to the composer (`take_over`) in memory once the store has the conversation
open. They wait there in a row of their own (`Handed`), which only its own button sends, never
Return or Send: a press that was meant for New Message can arrive any time later, and no timer
tells. The row stands under the field, where New Message has its files. A message of text alone has
its field there, which is up to nd: input acts only on what was on screen when it was made. The row
is bound to the `Session` (store, account revision, still running) of the click in New Message, and
`stranded` files come back as new messages of their own, each with the recipients it was for
(`Root::waiting`, "Show" in New Message): what is being written keeps its own files. A server that
stops naming its account ends the session too. With a deleted conversation its files are gone. What
New Message wrote to disk (`Written`, owned before its first byte) goes with the file it is for,
unless that is sent.

A send carries the `ServerMarks` it was written for, and `transport::looks_the_same` asks the
server for them again right before each send, after everything else that takes time: a tunnel
that leads to another Mac, or another account on the same one, does not drop the connection.
Every other change is checked against the server that was shown at the click: each call of
`Transport` that changes something takes a `Cleared`, which only `looks_the_same` can make.
Typing is the exception. A mark that is missing on either side counts as different.

With Petrel the mark is the SHA-256 of its certificate (`MacMark::Certificate`), and it is proof:
no connection is made to anything that does not hold the certificate's key, before a byte of the
token leaves. The account still has to match. A send written for a BlueBubbles server does not go
to a Petrel by itself, nor the other way round, also on the same Mac: it asks for Try Again.
The rest of this part is about BlueBubbles.

This is a best effort to notice another server, made for a stable Mac with one account, and
not proof of which one it is. BlueBubbles reports no hardware or install id, only
`user@hostname`, which follows the network and is not used. The marks are the message at one
row of its table (`row`, `guid`) and the account: `detected_icloud`, or `detected_imessage`
on a Mac that leaves that out. What goes unseen:

- The account comes from the other of those two fields and reads the same.
- Two databases with the same message at that row: a clone, a restored backup or a migrated Mac.
- A new iMessage account while the newest iMessage chat is still one of the old account, as
  `detected_imessage` is the login of that chat; or one that differs from the iCloud account.
- A server that changes between its answer and the request that follows.

After a refusal the app goes by the server that is there now, so the next click is meant for
that one. If exactly the message at that row is deleted on the Mac, what was written before
the next pass fails and asks the user.

A state file that cannot be used stays where it is until the next write replaces it, with a
copy in `state.json.unreadable`. Only the outbox is taken over from it (`StateCache::load`).
An entry without a state is from an older build and counts as attempted, one without
`marks` is left to the user.

Another server or password makes a new store on the same outbox and cache file, so it
starts only once the old one has stopped (`StoreOptions::after`), the cache written and
closed. Another agent url or token goes to the running store (`set_agent`). However
the app quits, the process waits for `stop` before it is gone (`bridge::stop_store`). The
connection itself is retried with backoff until it comes up, and `status` is what the
transport said last, never what the launch assumes.
The reconcile sweep asks for ten messages at a time and keeps paging, so a
long absence catches up progressively instead of in one request that hangs.
It re-reads the open thread before the sweep, so what is on screen never waits
for the backlog. Threads nobody has opened are paged in the background after
every pass (`warm_threads`), newest conversation first, one page at a time with
a gap between them, so opening a chat left alone for days paints from memory
instead of waiting on a fifty-message request. The same pass downloads the
media of the last dozen messages in the fifteen most recent chats
(`warm_media`), so a thread opens with its photos, videos and voice notes on
disk rather than a row of placeholders. `warm_budget` decides what is worth
pulling: images and audio up to 25 MB, video up to 60 MB, everything else (a
PDF, a zip) left to a click, which is the bargain the thread already makes.
`warmChats: 0` in the config turns both off.

A chat is read when it is opened or used (a click, a scroll, a key in its
pane), and the read is remembered with the date it covered (`read_locally`,
in the state cache too): chat.db only records a read when the Mac sends the
receipt, so without that the next pass over the chat list would put the dot
back. A newer incoming message makes the chat unread again.

A Focus on the other end shows up twice. The message carries it: chat.db's
`was_delivered_quietly` and `did_notify_recipient` become `delivered_quietly`
and `notified`, and the receipt under the last thing I sent reads "Delivered
Quietly" with a Notify Anyway button (`store.notify_silenced`, which is
`POST /message/:guid/notify`). The person carries it too:
`GET /handle/:address/focus` answers `silenced`, `none` or `unknown`, so
`refresh_focus` asks about the open conversation on open and every minute after,
and the same pass that warms threads keeps an answer for the fifteen most
recent one-to-one chats (`warm_focus`, a ten minute TTL) so the sidebar and the
header can show the moon without each thread being opened first. Answers are
keyed by `focus_key`, one entry per person rather than per number, and
`conversation_focus` reads them back.

None of that is re-pulled after a restart. `StateCache` (`cache.rs`) keeps the
chat list, contacts and the last 100 messages per chat in
`$XDG_CACHE_HOME/messages/state.json`, written debounced and atomically and
parsed on the blocking pool (about 2 ms for a megabyte), and the window paints
from it before the server answers; the messages carry the
`localPath` of anything already downloaded, and the client resolves that path
again for every message it maps, so a file in the attachment cache is never
fetched twice. A message the server sends again keeps the attachment size the
client read from the file header (`measured`): the server's own size ignores
EXIF, so without that the open thread recropped its photos every sweep. What
a restart does cost is one page of the open thread and the sweep since the
saved cursor.

`apps/mac-agent` (`@messages/mac-agent`) runs on the Mac as a launchd user
agent (`scripts/install-mac-agent.sh`, label `es.canarycoders.messages.agent`,
port 1236, token in `~/.config/messages/agent.json` or in the file its `tokenFile`
names). The client's `agent_token_file` setting reads the same kind of file, so a host
spec can hand one secret to both. Either side follows a link and then checks what it
opened (a regular file, owned by the user it runs as, no access for anyone else), and a
named file without a token leaves the agent off (`settings::AgentProblem`): it never
falls back to the token in `config.json`. It decrypts the Find My
caches with keys from `~/.config/messages/findmy/` and serves
`/findmy/friends` and `/findmy/devices`; `/health` says which keys exist and
whether Find My is running. It also keeps `~/.config/messages/prefs.json`, the
pinned and muted state and GIF favorites shared between clients (`PUT /prefs`,
newest entry per chat or gif id wins, an unfavorite kept as a tombstone), and
reports the chats pinned in Messages.app itself, read from
`~/Library/Preferences/com.apple.messages.pinning.plist`. The details panel's
map is `GET /findmy/snapshot` (`maps/snapshot.ts`): `MKMapSnapshotter` centred
on the coordinate, run through a Swift helper compiled once into
`~/.config/messages/bin` and keyed by its source hash, cached ten minutes
by rounded request. No agent means a neutral placeholder, never a tile
server. The client talks to it through `MacAgentClient` in `crates/core/src/agent.rs` when
`config.agent` is set; `is_pinned` in the same file decides between a Mac pin
and a client change, comparing the Mac's list against `pinnedAt`, which only a
pin moves. `updatedAt` is the whole entry's clock, so a draft syncing while you
type used to read as a pin change and unpin the chat.

Nothing on the Mac refreshes those caches unless FindMy.app is running, and it
only refreshes them for about five minutes after it launches: hidden, it then
goes quiet. With the app closed `Devices.data` never changes at all and
findmylocateagent keeps only the friend whose push arrived last, which is how a
panel opened on Monday shows Wednesday's location. So `findmy/refresher.ts`
keeps the app running hidden (`open -g -j`) and watches the source mtimes,
restarting it (SIGTERM, since an `osascript` quit would need automation rights
the agent cannot ask for) whenever they stop moving for 45 seconds. A Find My
someone is using is refreshing on its own and is never restarted under them.
Setting `keepFindMyOpen` to false in `agent.json` leaves the app alone.

Both payloads are memoized on their source files' mtimes rather than a TTL, and
`GET /findmy/stream` (`findmy/feed.ts`) watches those files and pushes a
snapshot whenever one changes: `MacAgentClient::stream_findmy` reads that stream
and the store applies it while the details panel is open, so someone who moves
shows up in seconds. The minute poll stays as the fallback, and an answer to it
that arrives after a push has landed is dropped rather than allowed to
overwrite it.

Colours live in `crates/desktop/src/theme.rs`, a GPUI `Global`. A flat JSON of
palette tokens at `~/.config/messages/theme.json` overrides them and is
polled every second off the UI thread, which is how matugen drives the app on
Linux (template in the nix config, `matugen-templates/messages.json.tmpl`).
A change calls `refresh_windows`, which redraws cached views too.

The composer's GIF picker talks to the Klipy GIF API through `KlipyClient` in
`crates/core/src/gifs.rs`, shown only when `config.klipy` (an `apiKey`) is set.

Pictures, videos and documents open in nd's preview window (`nd::preview`, fed by `previews.rs` and
`viewer.rs`), not in another app: a click or a double click opens it beside the
conversation and a video plays at once. Fix the window itself in NativeDesktop, not here. nd
decodes video through Media Foundation on Windows and GStreamer on Linux (nd loads it
with dlopen; the package wraps the binary with `GST_PLUGIN_SYSTEM_PATH_1_0` for base, good and
libav, and the nd dev shell provides the same set). macOS opens Quick Look instead. A file the
platform cannot decode, or of a kind nd has no preview for, stays in the window as its icon and name, with the Open button: never open one
unasked, its sender chose its name.

A received file is a stranger's bytes, so no external program starts on one unasked. Pictures, HEIC
stickers, the photos of contacts and groups and a JPEG on Copy included, are decoded in nd's
sandboxed helper (`ui::decoded`, set as the core's `PictureDecoder`), and so is a video's poster (`nd::preview::poster`, Linux only). `Thread::fetch_posters`
asks for those of the rendered rows, three at a time, drops the task of a row that scrolled away, and
keeps each as `<guid>.poster.jpg` in the attachment cache (`media.rs`), where all posters together
take at most 64 MB: the ones shown the longest ago go first. An id from a server becomes part of a
path only through `attachments::file_of`, which refuses one that could lead out of the folder. A video nd gives no poster of shows a plain box
with the play mark. A GIF to send is made smaller in process (`gif.rs`). Voice notes play through
nd's guarded audio player (`Thread::play_audio`), as the server converted them or as the CAF or AMR
they were. One it refuses says so and has an Open button.

The helper is this executable started again (`--nd-helper`), and `Application::new` takes over in it. So
`app()` is the first call in `run`, before anything that writes, claims or starts a thread;
`tests/helper.rs` starts one and checks that nothing of the app ran.

`crates/core/src/assistant.rs` (`CanaryLlmClient`) backs the summarize,
translate and transcribe buttons in the desktop UI; every call is triggered by
a click, never a timer or an incoming message, sends at most the last 200
messages with attachment bytes stripped, and only ever displays its result.

Find My keys come from `manonstreet/findmy-key-extractor`, driven by
`scripts/findmy-keys-mac.sh`. Two things bit us: the extractor needs Apple's
`stat`/`id` (the script puts `/usr/bin` first because Nix coreutils shadow
them), and the decrypted `LocalStorage.db` must have its WAL header bytes
reset to 1 or SQLite refuses a read-only open (`localstorage.ts`).

## Commands

```
cargo run --release -p messages                        # against ~/.config/messages/config.json
MESSAGES_DEMO=1 cargo run --release -p messages        # fixtures, no Mac needed
cargo test -p messages-core petrel                     # the Petrel client and the store on it, against a fake over TLS
cargo test -p messages-mcp                             # the MCP server, against a scripted BlueBubbles and Petrel
cargo test --workspace                                 # core tests, the desktop unit tests and the audit
ND_REAL=1 cargo test -p messages --test thread         # tier 3: the real window on the demo data
bun run agent                                          # the Mac agent, on the Mac
nix build .#messages                                   # the Linux package (nix/package.nix), build it on a Linux box
```

Env overrides: every setting as `MESSAGES_<KEY>` (`MESSAGES_SERVER_URL`, which can be a whole
pairing link, `MESSAGES_DEMO=1`), plus the secrets `MESSAGES_SERVER_PASSWORD`, `MESSAGES_AGENT_TOKEN`,
`MESSAGES_KLIPY_KEY`, `MESSAGES_CANARYLLM_KEY`. Frame timings and incident bundles are nd's
(the dev HUD, `nd diagnose`). Settings live in `config.toml` in the app's config directory,
secrets and per-chat prefs in `$XDG_CONFIG_HOME/messages/config.json`, the attachment cache in
`$XDG_CACHE_HOME/messages/attachments`.

`nix/package.nix` is the flake's package and `nix/hm-module.nix` its Home
Manager module (`programs.messages`). It installs the icon under `share/icons/hicolor` by
the app id, which notifications reach through the desktop entry. It never owns `config.json`,
which the app writes itself. A second launch hands over to the first
(`nd-ipc`'s instance lock, `rt::claim_instance`) and exits; demo runs skip it.

On NixOS, build and run inside the dev shell (`nix develop -c cargo run ...`):
it provides pkg-config, the headers, and the dlopened
Wayland, Vulkan and fontconfig libraries on `LD_LIBRARY_PATH`. Keep `flake.nix` git-tracked or
the flake is invisible. `scripts/install-linux.sh` installs the desktop entry
and icon so GNOME and Hyprland match the window's app id
(`dev.formalsnake.messages`).

Linux boxes: `ssh e1504g` (NixOS, GNOME on `wayland-0`, Intel iGPU) and
`ssh g815` (NixOS, Hyprland on `wayland-1`; dual-boots into Windows as
`desktop-vjmk52d`, `ssh windows`). Their shell is fish, so pipe scripts
through `bash -s`. Sync with `rsync -a --exclude node_modules --exclude .git
--exclude target . <host>:~/Developer/messages-rust/`, never into
`~/Developer/messages` there. `scripts/linux-headless.sh <bin> <png>` runs the
app in its own headless sway and prints RSS and CPU, so nothing touches the
desktop session; GNOME refuses screenshots from outside its own tools. On
Windows the toolchain is rustup plus the VS 2022 C++ build tools, a GUI
process has to be started in the console session (a `schtasks /IT` task), and
GPUI answers the caption hit test from the last mouse move it saw, so a
`WM_NCHITTEST` probe has to move the cursor there first.

## NativeDesktop notes

- The thread is `nd::list` bottom-aligned with `Follow::Tail`; rows are keyed by message and
  versioned by what they show (`thread.rs::version`), so the list re-renders only rows that
  changed. Never hand it the same keys from inside a render without the versions: before
  nd's own fix that was a render loop.
- Message, attachment and conversation commands are actions (`actions.rs`) handled in
  `root.rs`: menus and taps dispatch from wherever focus is, usually the composer.
- Text is plain: nd has no rich text, so bold, italic, mentions and the sized effects of a
  message's runs show as plain text, and links become cards. `docs/nd-parity.md` lists every
  such loss against the GPUI build.
- Settings are `MessagesSettings` (`settings.rs`); after changing a field run
  `MESSAGES_WRITE_SCHEMA=1 cargo test -p messages settings` to rewrite
  `nix/settings.schema.json` and the generated `nix/settings-options.nix`.
- On macOS build outside a Nix shell's SDK (`env -u SDKROOT -u DEVELOPER_DIR`) and through
  `/usr/bin/clang` (`.cargo/config.toml`); the Swift runtime nd links needs Apple's linker.
- `tests/thread.rs` drives the real app over nd's automation socket (`ND_REAL=1`);
  `tests/appearance.rs` is nd's appearance audit on the demo data.

## The pairing link

`petrel://host:port/#token.fingerprint` is address and secret in one. `petrel::split_link` takes it
apart wherever it is entered: the address is `server_url` in `config.toml`, and
`token.fingerprint` is the password in `config.json`. A link written whole into `config.toml`
works, and its secret is moved out (`connect::keep_link`) where the app may write that file. The
secret of one kind of server never goes to the other when only the address changes. No error or
log line may carry it. `Server` (`petrel/mod.rs`) is the only way to a client for that address: TLS
1.3, the one certificate, no redirect and no retry.

## Server quirks worth knowing

- macOS 26 chat guids start with `any;`; the service comes from participants.
- `POST /message/query` with `attributedBody` or `payloadData` in `with` is
  slow per message. Ask for 10 at a time; a request for 150 hung the server
  for two minutes.
- Attachments: download without `original=true` so HEIC becomes JPEG and CAF
  audio becomes AAC (labelled mp3). See `download_plan` in `map.rs`. Stickers
  are the exception: an iOS 17 sticker is HEIC with an alpha plane and the
  server's sips conversion flattens it onto black, so the client fetches the
  original and has nd's helper decode it (`heif_to_png`), caching the result as
  `<guid>.png`. Without a decoder (the MCP server) it takes the flattened one.
- Every cache entry is a symlink to a file named by its SHA-1
  (`share_by_content` in `dedupe.rs`), and the store hands back that
  shared path. GPUI keys decoded images on the path string, so the same GIF
  sent forty times is one decode and one set of textures instead of forty;
  previews, tiles and tail cuts key on the file name for the same reason.
  `cached_file` follows only the link itself, never the directories above it,
  because `realpath` would spell the same file two ways on macOS.
- The attachment `width`/`height` the server reports ignore EXIF
  orientation, so a portrait iPhone photo arrives as a landscape box and the
  renderer, which does turn the pixels upright, paints past it into the next
  row. `image_size` in `image.rs` reads the file header, orientation included,
  and `attachment_src` trusts it over the server.
- Editing a message through the helper on macOS 26 calls an `IMChat`
  selector that no longer exists, Messages.app crashes, and the helper is gone
  for 30 s. `capabilities_for` turns `edit` off when the reported macOS major
  is 26 or later. Unsend and tapbacks are fine.
- Private API events (`typing-indicator`, `chat-read-status-changed`) can
  name a chat with the old `iMessage;-;` prefix while chat.db on macOS 26
  says `any;-;`; the store resolves them by identifier.
- FaceTime: `POST /facetime/answer/:uuid` makes the Mac answer, mint a link,
  admit the first joiner and hang up its own side 15 s later
  (bluebubbles-helper#38). With "FaceTime Calling" off in the server settings
  only the legacy `incoming-facetime` event fires and nothing can be answered.
  The FaceTime helper needs `enable_ft_private_api` and does not inject on
  macOS 26 (bluebubbles-server#776).
- Focus status (`GET /handle/:address/focus`) is Monterey and newer and needs
  the private API, so `capabilities_for` gates it on both; the same goes for
  `wasDeliveredQuietly` and `didNotifyRecipient`, which the server also leaves
  out of the message it serializes for a notification. Someone who does not
  share their Focus with this Apple ID answers `unknown`, not an error.
  On macOS 27 the helper fails every Focus call with "Selector not found!";
  the calls queue until the server stops answering, so `capabilities_for`
  turns Focus off there and a failed check waits out its TTL like an answer.
- Scheduled sends (`POST /message/schedule`) are `Transport::schedule_text`,
  `list_scheduled` and `cancel_scheduled`; the server holds and fires them, not
  the client.
