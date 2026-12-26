# Rust parity checklist

Every user-visible feature and behaviour of the TypeScript client the Rust
client replaced, with the TS source it came from. The TS client was removed
after commit ef55bdd; the paths below are relative to `packages/core/src/`
for core items and `apps/desktop/src/ui/` for UI items at that commit
(`git show ef55bdd:<path>`).

## Core

### Connection and reconnect
- [x] Connect retries forever with backoff 2 s doubling to 30 s until the server answers; only `stop` gives up (store.ts:127-128, 434-448)
- [x] `connection_error` holds why the last attempt failed while not online; cleared on success (store.ts:439-442, 583)
- [x] Waiting sleeps are cut short by `stop` and by a reconnect (store.ts:451-461, 585)
- [x] Transition to online after being offline: wake sleepers, reconcile if chats exist, sync prefs; every Online event flushes the outbox (store.ts:581-590)
- [x] `connect` fetches `/server/info` first, emits `Server`, then contacts; with a seeded contact index the socket opens without waiting for contacts (bluebubbles/client.ts:153-177)
- [x] Opening a new socket closes the previous one so a retry never leaves two reconnecting (bluebubbles/client.ts:623-625)
- [x] Socket options: websocket transport only, `password` as a query parameter (bluebubbles/client.ts:627-630)
- [x] Socket auto-reconnects like socket.io-client (1 s to 5 s, jitter, forever) and every `connect` refetches `/server/info` (bluebubbles/client.ts:634-646)
- [x] `connect_error` and `disconnect` emit Offline with the reason (bluebubbles/client.ts:648-658)
- [x] Capabilities recomputed from every `Server` event (store.ts:592-594; model.ts:204-225)
- [x] REST: `/api/v1<path>?password=`, 30 s timeout, 5 min for uploads and downloads (bluebubbles/client.ts:735-767)
- [x] Envelope unwrap: `encrypted: true` fails with "Turn off \"Encrypt communications\" in the BlueBubbles server settings"; status >= 400 fails with the server's message (bluebubbles/client.ts:777-788)
- [x] Send method is `private-api` when private API and helper are both on, else `apple-script` (bluebubbles/client.ts:501-503)

### Capabilities
- [x] Private API features need `private_api && helper_connected` (model.ts:205)
- [x] `edit` and `facetime` off on macOS 26 and later (model.ts:209-210)
- [x] `scheduled_messages` on whenever server info exists (model.ts:222)
- [x] `focus_status` needs private API and macOS 12 or later (model.ts:223)
- [x] UI hides what the server cannot do instead of failing on click (CLAUDE.md "Mac gateway setup")

### Outbox
- [x] Sends go one at a time, in order (store.ts:1169-1205)
- [x] Queue waits while offline and flushes on reconnect (store.ts:1177, 587)
- [x] A server refusal (`TransportError::Server`) fails the message at once (store.ts:1194-1196; transport.ts:272-284)
- [x] A connection that was never made fails the message, which only the user sends again; any other network failure may have arrived and is never repeated either (store.ts:129-130, 1197-1199)
- [x] A send whose socket echo already replaced the optimistic row counts as done even if the HTTP reply was lost (store.ts:1179-1183, 1189-1192, 1207-1210)
- [x] Optimistic row with temp guid `temp-<ms>-<n>` appears immediately (store.ts:135-139, 1083-1098)
- [x] Attachment send: optimistic row carries the local path, mime and size; the sent row keeps the local path (store.ts:1130-1157)
- [x] Socket echo matched to the optimistic row by its temp guid and by nothing else: one without it, of an attachment too, is a row of its own until the answer to the send names the same message (differs from store.ts:929-934, 233-237)
- [x] Failed row shows `error`; Try Again (Send Again when it may have arrived) removes it and resends text (with effect) or the first attachment (store.ts:1222-1229)
- [x] Service of a send is the latest non-event message's service, else the chat's, else iMessage (store.ts:1212-1220)
- [x] Sidebar footer shows queued sends count (sidebar.tsx:240-250; store.ts:1164-1167)
- [x] Reply sends `selectedMessageGuid` and `partIndex: 0`; effect sends `effectId` (bluebubbles/client.ts:275-290)
- [x] Attachment upload is multipart `attachment`, `chatGuid`, `method`, `name`, `tempGuid`, `isAudioMessage` (bluebubbles/client.ts:292-304)

### Reconcile
- [x] Runs every 30 s (`reconcile_every_ms`, 0 disables) and after every reconnect (store.ts:402-403, 586)
- [x] Rust only: every 5 s between passes, the rows after the cursor alone (`look_for_rows`), for the late rows BlueBubbles sends no event for
- [x] One pass at a time; skipped while not online (store.ts:633)
- [x] Order: address book, chat list, the open thread's newest page, the sweep, then the receipts and edits since the last pass (store.ts:637-658)
- [x] Sweep: 10 rows of the message table per request from `AppState::cursor`, a row number and not a date, because iCloud stores messages long after their own date; over `REPAGE_ROWS` behind, or a table built anew, pages the threads again instead
- [x] Scheduled list refreshed at the end when supported (store.ts:660)
- [x] After each pass: trim, warm threads, warm focus (store.ts:664-667)
- [x] Chat list paged 200 at a time up to 5000; the first page paints on a cold start, a refresh keeps the old list until complete (store.ts:753-776)
- [x] Chats that arrived through the socket during a refresh stay (store.ts:771-772)
- [x] A refresh that changed nothing changes no identity and repaints nothing (store.ts:767-775, 209-215)
- [x] Reactions on chat rows' last messages are stashed during refresh (store.ts:764-766)
- [x] Rows other than the open conversation are trimmed to 100 and get `has_older = true` back (store.ts:108-109, 730-742)

### Messages, tapbacks, receipts
- [x] Messages kept ascending by date; insertion keeps order (store.ts:159-165)
- [x] Merge with an existing row keeps read/delivered dates, quiet-delivery flags, measured attachment sizes, local paths, tapbacks and temp guid when the new copy omits them (store.ts:937-956, 223-230)
- [x] A re-read that changes nothing does not touch state (store.ts:952-953)
- [x] Reactions never appear as rows; they fold into the target's tapbacks (model.ts:129-133, 247-249; store.ts:919-924)
- [x] Reaction for a target not yet loaded is kept pending and folded in when the target arrives (store.ts:870-884, 958-962, 989-995)
- [x] One tapback per person per message; a new one replaces the author's earlier one; removal matches kind and emoji; blank senders are never the same person (store.ts:184-198)
- [x] Reaction with no sender in a 1:1 chat is attributed to the other participant (store.ts:902-911)
- [x] My react toggles optimistically (same kind and emoji removes), rolls back with a toast on failure (store.ts:1231-1246)
- [x] Custom emoji tapbacks are offered only when `server/info` lists API version 2 and the Mac runs macOS 15 or later; a 1.x server refuses them with a 400 (`Capabilities::emoji_reactions`)
- [x] Edit is optimistic with `dateEdited`, sends `Edited to “<text>”` as backwards-compat text, rolls back on failure (store.ts:1248-1259)
- [x] Unsend is optimistic with `dateRetracted`, rolls back on failure (store.ts:1261-1271)
- [x] Notify Anyway sets `notified` optimistically, `POST /message/:guid/notify` (store.ts:1273-1284; bluebubbles/client.ts:480-482)
- [x] Incoming new message updates the chat row's last message, activity and unread (unread unless it is the open conversation; read elsewhere clears it) (store.ts:969-976)
- [x] Incoming message in the open conversation sends a read receipt at once (store.ts:978-979)
- [x] Message for an unknown chat fetches the chat (store.ts:980-985)
- [x] An incoming message clears the typing bubble for every member (store.ts:986)
- [x] Incoming notification hook for new messages and added tapbacks in unmuted chats, not for silent (sweep, page) applies unless the message is under two minutes old and unread (store.ts:873-876, 977)
- [x] Group events (itemType 1, 2, 3) mapped to rename, join, leave, photo (bluebubbles/map.ts:272-284)
- [x] `error` code becomes "Not delivered (error N)" (bluebubbles/map.ts:634)

### Conversation merging
- [x] 1:1 chats sharing a contact, else a normalized address, fold into one conversation (conversations.ts:26-50)
- [x] Alphanumeric sender ids stay apart (conversations.ts:34-35)
- [x] Most recently active member is the primary; the sidebar lists it and sends go to it (conversations.ts:43-47)
- [x] Selection follows its conversation when another member becomes primary (store.ts:329-334)
- [x] Merged thread, unread, typing, has-older, loading and handles read across members (conversations.ts:70-104)
- [x] Message actions use the message's own `chat_guid`; drafts, replying and editing key on the primary (CLAUDE.md "Why a store")
- [x] `select_chat` resolves any member to the primary (store.ts:825-826)
- [x] Opening a conversation clears the unread dot at once, then pages every never-paged member (store.ts:834-839)
- [x] `load_earlier` pages every member back one page (store.ts:842-845)
- [x] Mark read walks every member; receipts respect the conversation's read-receipts pref and the capability (store.ts:1286-1300)
- [x] Mark unread forces the dot locally because the Mac leaves `dateRead` alone; cleared by a read event or a new message (store.ts:261-262, 1302-1307, 612, 966)
- [x] Private API events naming `iMessage;-;` resolve to the `any;-;` chat by identifier (store.ts:778-785)

### Cache (state.json)
- [x] `$XDG_CACHE_HOME/messages/state.json` (macOS `~/Library/Caches/messages`), version 1 (cache.ts:123-130; config.ts:280-285)
- [x] Paints chats, contacts, the selected chat and up to 100 messages per chat before the server answers (store.ts:374-387)
- [x] Cached chats start with `has_older = true`, or never paged when the cache has no cursor; contacts seed the transport's index (store.ts:376-386)
- [x] With a cache: go online, reconcile, then page the open thread if it was never paged (store.ts:391-395)
- [x] Writes debounced 2 s, those for the outbox at once and synced, snapshot taken when the timer fires, atomic temp file per instance, dir 0700, file 0600 (cache.ts:132-203)
- [x] Sends that are not confirmed are kept in the file with where they stand, in its outbox part and never among the cached messages (cache.ts:226-227 leaves them out)
- [x] Corrupt file is kept as `state.json.unreadable` and replaced by the next write; what waited to be sent is taken out of it, or the user is told it is lost; a null mime reads back as `application/octet-stream` (cache.ts:156-173, 205-221)
- [x] `stop` flushes so the file is complete (store.ts:430; cache.ts:185-196)
- [x] Cached messages keep `local_path`; the client re-resolves cached files for every mapped message so nothing downloads twice (bluebubbles/client.ts:609-621)

### Warm threads, media, focus
- [x] After every pass, page the 40 most recent chats that were never paged or hold fewer than 20 rows, newest first, 400 ms apart (store.ts:113-117, 677-698)
- [x] Download media of the last 12 messages in the 15 most recent chats, 150 ms apart (store.ts:118-123, 693, 705-721)
- [x] Warm budget: images and audio up to 25 MB, video up to 60 MB, everything else waits for a click (store.ts:146-150)
- [x] `warm_chats: 0` turns warming off (store.ts:678-679)
- [x] Background page failures never toast (store.ts:861-864)
- [x] Focus asked for the open 1:1 conversation on open and every 60 s, answers reused for 45 s (store.ts:96-99, 406-408, 540-559)
- [x] Focus warmed for the 15 most recent 1:1 conversations with a 10 minute TTL, 150 ms apart (store.ts:100-105, 566-577)
- [x] Focus keyed per person (`focus_key`), only the primary address asked, failures silent and retried (conversations.ts:106-118; store.ts:544-557)
- [x] `GET /handle/:address/focus` maps `silenced`, `none`, anything else `unknown` (bluebubbles/client.ts:475-478)

### Typing
- [x] Typing sent on the first keystroke, stop after 3 s idle, on empty draft, on send and on leaving the chat (store.ts:124, 997-1012, 1048-1055, 828)
- [x] A stop the network lost stays owed and is retried (store.ts:1052-1054)
- [x] Stop typing goes through the socket `stopped-typing` emit with a 5 s ack, because server 1.9.9's DELETE route starts typing (bluebubbles/client.ts:410-423)
- [x] Incoming typing bubble auto-hides after 60 s (store.ts:125-126, 1039-1046)
- [x] `stop` sends every owed typing stop (store.ts:427-428)

### Drafts and prefs sync
- [x] Drafts per conversation; editing a message loads its text; reply and edit are mutually exclusive (store.ts:997-999, 1057-1068)
- [x] Draft synced to the Mac agent debounced 2 s; cleared on send; off for the demo transport (store.ts:131, 1014-1037)
- [x] A remote draft never overwrites newer local text (store.ts:265-266, 1385-1392)
- [x] Pin, mute, read receipts saved to config `chats` and pushed to the agent (store.ts:1309-1338)
- [x] `pinnedAt` moves only on a pin change, so typing never unpins a Mac-pinned chat (store.ts:1331-1335; agent.ts:389-394)
- [x] Mac pin wins unless this client pinned or unpinned after the Mac list was edited (agent.ts:389-394)
- [x] Merge: newer `updatedAt` wins per chat; legacy untimed pins yield once the Mac list is known (store.ts:1367-1380)
- [x] Mac pin list maps a group id, chat guid or address to the conversation's primary (store.ts:787-804, 1381-1384)
- [x] Prefs synced on start and on every reconnect (store.ts:404, 588)
- [x] Chats sorted pinned first, then by last activity (store.ts:152-157)

### Scheduled sends (core)
- [x] `POST /message/schedule` with `type: send-message`, payload `{chatGuid, message, method}`, `scheduledFor`, `schedule: {type: once}` (bluebubbles/client.ts:371-381)
- [x] `scheduledFor` comes back as an ISO string (bluebubbles/client.ts:73-98)
- [x] List keeps only `send-message` items; cancel is `DELETE /message/schedule/:id`, optimistic with rollback (bluebubbles/client.ts:383-390; store.ts:1120-1128)
- [x] Scheduling clears the draft, reply and edit state (store.ts:1102-1118)
- [x] Schedule time parser: `HH:MM`, `tomorrow HH:MM`, `YYYY-MM-DD HH:MM`, 24-hour, rejects past times, error strings verbatim (format.ts:76-129)

### Chats and groups
- [x] Delete asks the server once and drops the chat when it says so, selects the first remaining chat, forgets drafts and flags; refused offline and while a message in it is not sent; without an answer the chat stays (store.ts:1409-1441)
- [x] Create chat `POST /chat/new` then select it; failure toasts and keeps the screen open (store.ts:1461-1471; bluebubbles/client.ts:356-361)
- [x] Rename, add participant, remove participant optimistic with rollback (store.ts:1473-1508)
- [x] Group events refetch the chat after the event message (bluebubbles/client.ts:673-683)
- [x] Group icon fetched only for groups, square cut, six at a time, 3 s timeout, 404 remembered for the session (bluebubbles/client.ts:515-521, 557-607)
- [x] Contact avatars saved as `contact-<id>.jpg` plus square `contact-<id>.png`, rewritten only when the size changes, four decoded at a time (bluebubbles/client.ts:100-117, 536-555)
- [x] Contacts request asks for `extraProperties=avatar` and falls back to the plain list (bluebubbles/client.ts:265-273)
- [x] Contact names: displayName, else first and last, else nickname, else first address (bluebubbles/map.ts:684-708)
- [x] Contact lookup by exact digits, then last nine digits, emails case-insensitive (bluebubbles/map.ts:717-758)
- [x] Unread approximated from an unread incoming last message (bluebubbles/map.ts:664)
- [x] Chat service from the last message's handle, else the guid prefix, else participants (macOS 26 `any;` guids) (bluebubbles/map.ts:187-200, 648)

### Mapping (bluebubbles/map.ts)
- [x] U+FFFC stripped and text trimmed (map.ts:167-176)
- [x] Lone surrogates replaced with U+FFFD before anything reaches the UI; in Rust also before serde_json parses the body (map.ts:158-166)
- [x] `p:N/` and `bp:` guid prefixes stripped for reactions and replies (map.ts:201-211)
- [x] Associated types: named, `-`named removal, `sticker`/`1000`, `2000`-`2005` add, `3000`-`3005` remove, other 2xxx/3xxx custom emoji taken from the text (map.ts:213-270)
- [x] Attributed body to parts: bold, italic, underline, strike, link, mention, text effects, attachment placement, UTF-16 ranges, part boundaries, outer whitespace trimmed, plain bodies return none (map.ts:399-555)
- [x] Text effect codes 4 ripple, 5 big, 6 bloom, 8 nod, 9 shake, 10 jitter, 11 small, 12 explode (map.ts:413-422)
- [x] Rich link previews from `payloadData` NSKeyedArchiver, image from the attachment substitute index (map.ts:300-397)
- [x] Audio duration from attachment metadata seconds (map.ts:583-596)
- [x] Every mapped message resolves cached attachment paths (bluebubbles/client.ts:609-621)
- [x] `loadMessages` asks `with=attachments,message.payloadData,message.attributedBody,attributedBody`, DESC, then sorts ascending (bluebubbles/client.ts:213-230)

### Attachments and the cache dir
- [x] Download without `original=true` for HEIC/HEIF/TIFF (to `.jpg`) and CAF (to `.m4a`), original for everything else (map.ts:557-572)
- [x] Stickers downloaded original and converted to PNG with their alpha in nd's decode helper; fallback to the server's flattened JPEG (bluebubbles/client.ts:334-354; image.ts:297-311)
- [x] Downloads stream to `<path>.part`, then rename; one download per guid at a time (bluebubbles/client.ts:312-354)
- [x] Every entry is a symlink to `<sha1><ext>`; the shared path is returned; hard link, then copy as fallbacks (dedupe.ts:427-454)
- [x] `cached_file` follows only the link itself (dedupe.ts:456-474)
- [x] Image size read from the file header with EXIF orientation, trusted over the server's size and kept as `measured` (store.ts:1556-1572; image.ts:238-288)
- [x] Contact photos and group icons cut square on disk for Linux (image.ts:392-410)

### Search (core)
- [x] Operators `from:name`, `from:me`, `has:photo|image|video|file|link`, `before:YYYY-MM-DD`, `after:YYYY-MM-DD`, `in:name`, quoted values (search.ts:1-73)
- [x] Unknown operator values fall back to text (search.ts:48-73)
- [x] `from:` resolves contact names to all their addresses, then handle names, then the literal (search.ts:80-92)
- [x] `in:` with no match returns nothing (search.ts:99-119)
- [x] `before:` is exclusive (minus 1 ms), `after:` inclusive (search.ts:111-116)
- [x] Where clauses for fromMe, senders, attachment mime classes, links (URL balloon or `%http%`), chat guids (bluebubbles/client.ts:800-832)
- [x] Free text is `message.text LIKE %q% COLLATE NOCASE`, DESC, limit 50 (bluebubbles/client.ts:232-248)
- [x] Switcher fuzzy ranking: subsequence, word-start bonus 8, run bonus 6, length penalty 0.15, top 8 (fuzzy.ts:1-56)

### Find My (core)
- [x] Off without `config.agent`; `unavailable` after a failed fetch, quietly (store.ts:516-532)
- [x] Details panel open drives the SSE stream and a 60 s poll; closed stops both (store.ts:463-476)
- [x] Poll at most every 20 s; a push that landed during a poll wins (store.ts:91-94, 516-525)
- [x] Stream reconnects 1 s doubling to 30 s while open; a 404 agent falls back to the poll (store.ts:487-514; agent.ts:396-402)
- [x] SSE parser: messages end at a blank line, `:` lines are keepalives, `data:` lines joined (agent.ts:448-476)
- [x] A snapshot with no change about anyone is ignored (store.ts:478-485)
- [x] Locations keyed by normalized address (last 9 digits, emails lowercased) (findmy.ts:522-527; store.ts:480)
- [x] Map tiles: OSM z15 256 px, cached a day in `<cache>/tiles`, User-Agent `messages-linux/0.1 (github.com/FormalStudio/messages)` (findmy.ts:545-574)
- [x] Agent requests time out at 10 s, bearer token auth (agent.ts:404-427)

### GIF favorites and Klipy (core)
- [x] Favorites synced through `PUT /prefs` `gifs`; tombstone on unfavorite; newer `updatedAt` wins (store.ts:1340-1348, 1397-1405; gifs.ts:397-420)
- [x] Klipy trending and search, page param, 10 s timeout, key in the URL path (gifs.ts:446-487)
- [x] GIF variant chosen hd, md, sm, xs; preview sm, md, full (gifs.ts:449-454)
- [x] Full GIF saved as `klipy-<id>.gif`, preview as `klipy-<id>-preview.gif`, reused if present (gifs.ts:489-509)

### Export
- [x] Pages the conversation up to 2000 messages, shows "Exporting…", one export at a time (store.ts:133, 1443-1459)
- [x] Markdown: `# participants`, `## <weekday, month day, year>` on date change, `**Who** HH:MM  body [attachments] (glyph count, ...)`, unsent and group events as text (export.ts:1-56)
- [x] Written to `~/Downloads/<sanitized title> <YYYY-MM-DD>.md` and opened (export.ts:62-73; store.ts:1454-1455)

### FaceTime (core)
- [x] `ft-call-status-changed` incoming and disconnected become events; others ignored (bluebubbles/client.ts:693-704)
- [x] Legacy `incoming-facetime` JSON string gives a caller and no answer (bluebubbles/client.ts:706-723)
- [x] Answer: `POST /facetime/answer/:uuid`, status answering then ready with the link, link opened (store.ts:1522-1533)
- [x] Decline leaves the call only when it can be answered (store.ts:1535-1539)
- [x] Ended event only replaces a call that is not already ready (store.ts:618-621)
- [x] Start FaceTime: create link, send it in the chat, open it (store.ts:1541-1550)

### Assistant (CanaryLLM)
- [x] Summarize, translate, transcribe hidden without `config.canaryllm` (config.ts:270-271)
- [x] Every call triggered by a click, never a timer or incoming message (assistant.ts:7-8)
- [x] At most 200 messages, no attachment bytes, sender names never raw addresses (assistant.ts:24-25, 37-43, 126-132)
- [x] Chat completions 30 s, `max_tokens` 500, temperature 0.3, default model `gemini/gemini-2.5-flash-lite` (assistant.ts:13-22, 102-124)
- [x] Transcribe: queued `/api/llm/transcribe` elevenlabs `scribe_v2` base64, poll `/api/llm/queue/result` every 2 s, 202 means pending, 120 s and 90 polls cap (assistant.ts:139-174)
- [x] Translation target: `config.canaryllm.language`, else the system locale's language, else English (config.ts:251-252)

### Notifications (core)
- [x] Linux notify-send `--app-name=Messages --category=im.received --action=open=Open` with icon; the Open action selects the conversation and raises the window (notify.ts:226-256; app.tsx:81-88)
- [x] macOS osascript `display notification`; Windows toast with registered AppUserModelID (notify.ts:211-244)
- [x] Body: tapback "Name reacted ❤️ to “first 80 chars”", group prefix "Name: ", photo, sticker, video, audio, file and unsent summaries; removals silent (notify.ts:188-209)
- [x] Only when `config.notifications` is on and the chat is not muted (app.tsx:81-88; store.ts:977)

### Clipboard, open, audio
- [x] Paste files or an image from the clipboard (Wayland wl-paste, X11 xclip, macOS osascript, Windows PowerShell) into the attachment cache (clipboard.ts:369-432)
- [x] `text/uri-list` parsed to existing file paths (clipboard.ts:338-346)
- [x] Copy text (clipboard.ts:440-455)
- [x] Copy image as PNG bitmap on Linux (JPEG re-encoded once to `clip-<name>.png`), bitmap plus file on macOS and Windows, other files as a file (clipboard.ts:457-523)
- [x] Open URLs and files with xdg-open, open, or the Windows protocol handler (open.ts:1-15)
- [x] Link detection for http(s) and www., trailing punctuation trimmed (open.ts:17-34)
- [x] Voice notes play through nd's audio player; one at a time; playing state queryable (open.ts:36-69)

### Config keys and env vars
- [x] `config.json` in `$XDG_CONFIG_HOME/messages` else `~/.config/messages`, dir 0700, file 0600 (config.ts:277-328)
- [x] Keys: `server {url, password}`, `font`, `notifications` (default true), `demo`, `chats` (prefs), `agent {url, token}`, `klipy {apiKey}`, `gifFavorites`, `canaryllm {apiKey, model, language}` (config.ts:238-272)
- [x] Env: `MESSAGES_SERVER_URL` + `MESSAGES_SERVER_PASSWORD`, `MESSAGES_FONT`, `MESSAGES_DEMO=1`, `MESSAGES_AGENT_URL` + `MESSAGES_AGENT_TOKEN`, `MESSAGES_KLIPY_KEY`, `MESSAGES_CANARYLLM_KEY` (config.ts:304-319)
- [x] Env overrides never written back; saves merge into the file as it is (config.ts:321-328)
- [x] Unparsable config logs and loads defaults (config.ts:292-302)
- [x] Attachment cache in `<cache>/attachments`, avatars in `<cache>/avatars` (config.ts:287; bluebubbles/client.ts:527-529)
- [x] `MESSAGES_FRAME_OVERLAY` and `GPUIX_BACKGROUND` (desktop, see CLI section) (frame overlay behind `--features frame-overlay`)

### Demo transport
- [x] Fixtures with contacts, groups, replies, tapbacks, attachments, a Focus receipt; sends get a canned reply (demo.ts:1-302, 445-468)
- [x] `MESSAGES_DEMO=1` and the "Use demo data" button run on it; no draft sync and no cache (store.ts:1016; app.tsx buildTransport)

## Server quirks the Rust code must keep

- [x] macOS 26 chat guids start with `any;`; service from the last message's handle or participants (map.ts:187-200)
- [x] `POST /message/query` with `attributedBody`/`payloadData` is slow per message: 10 per request in the sweep (store.ts:110-111)
- [x] HEIC/TIFF and CAF converted server-side by not asking for the original (map.ts:557-572)
- [x] Stickers: original HEIC with alpha, converted client-side in nd's decode helper (bluebubbles/client.ts:334-354)
- [x] Server `width`/`height` ignore EXIF; the file header wins, including across re-reads (store.ts:217-230)
- [x] Edit crashes Messages.app on macOS 26: capability off (model.ts:206-215)
- [x] Private API events may use `iMessage;-;` while chat.db says `any;-;`: resolve by identifier (store.ts:778-785)
- [x] FaceTime answer admits the first joiner and hangs up 15 s later (bluebubbles-helper#38); needs "FaceTime Calling" on; helper does not inject on macOS 26 (bluebubbles/client.ts:489-499)
- [x] Focus status is Monterey+ and private API; `unknown` for people who do not share (bluebubbles/client.ts:473-478)
- [x] `wasDeliveredQuietly` and `didNotifyRecipient` absent from notification-serialized messages: never overwrite known values with absent ones (store.ts:939-947)
- [x] Scheduled `scheduledFor` returned as ISO string (bluebubbles/client.ts:67-98)
- [x] DELETE `/chat/:guid/typing` starts typing on 1.9.9: stop via socket `stopped-typing` (bluebubbles/client.ts:415-423)
- [x] "Encrypt communications" unsupported: explicit error (bluebubbles/client.ts:777-782)
- [x] `loadMessages` needs `message.payloadData` (bare name ignored) and both attributedBody spellings (bluebubbles/client.ts:215-219)
- [x] `chat/query` with `lastmessage` flips the sort; participants come by default (bluebubbles/client.ts:198-201)
- [x] Lone UTF-16 surrogates on live data: repair before parsing (map.ts:158-166)

## Desktop

### App shell and layout
- [x] Window title "Messages", app name "Messages" (apps/desktop/app.tsx:19-20)
- [x] Default window 1120x760, min 720x480 (apps/desktop/app.tsx:21-24)
- [x] Transparent titlebar on macOS only (apps/desktop/app.tsx:25)
- [x] Traffic light buttons offset x=16, y=18 on macOS (apps/desktop/app.tsx:26-27)
- [x] Window opens unfocused when GPUIX_BACKGROUND=1 (apps/desktop/app.tsx:28)
- [x] F12 cycles the frame-time debug overlay (hidden/minimal/full) (app.tsx:326-329) (behind `--features frame-overlay`, gpui's profiler hooks stay out of the default build)
- [x] Tooltip global delay 500 ms (app.tsx:167)
- [x] Sidebar compact width 248 below 900 px window width, else 300 (app.tsx:215; theme.ts:148-150)
- [ ] Bottom inset padding follows IME insets (app.tsx:197, 346) (open: gpui-pre 0.3.6 exposes no IME inset on desktop; IMEs draw their own candidate window there)
- [x] Main pane shows NewChat, the selected chat (header, thread, composer), or EmptyState (app.tsx:351-361)
- [x] EmptyState: "No conversation selected" (online) / "Connecting to your Mac…" / "Your Mac is not answering" with matching body copy (app.tsx:441-446)
- [x] EmptyState "New message" button with shortcut hint only when online (app.tsx:452-456)
- [x] Info panel slides by animating clip width 0 to 280 px, 0.28 s, EASE_DRAWER, content fixed width (app.tsx:363-377)
- [x] FaceTime banner shifts right by INFO_WIDTH+12 while the info panel is open (app.tsx:386)
- [x] Settings/connect screen overlays the app when opened or when offline with no chats and not demo (app.tsx:303, 420-433)
- [x] Notification click activates the window and selects the folded primary chat (app.tsx:81-88)
- [x] One store per connection (url, password, agent url, or demo); preference edits never reconnect (app.tsx:59-90)

### Connect screen
- [x] Title "Connect to your Mac" with BlueBubbles blurb (connect.tsx:73-76)
- [x] Server address placeholder "http://192.168.1.20:1234", autofocused when empty (connect.tsx:82-83)
- [x] Password field masked, autofocused when a URL is present (connect.tsx:85-86)
- [x] URL must match `^https?://\S+$` and password non-empty to enable Connect (connect.tsx:37)
- [x] URL trimmed, trailing slashes stripped (connect.tsx:39)
- [x] Button reads "Connecting…" while connecting, disabled when invalid (connect.tsx:100-102)
- [x] "Use demo data" only on first run (connect.tsx:103-107)
- [x] Error banner with alert icon (connect.tsx:90-97)
- [x] Close button "Close settings (Esc)" only when reopened with chats or demo (connect.tsx:78; app.tsx:430)
- [x] Server info block: BlueBubbles version, macOS version ("unknown"), iCloud account ("not detected"), Private API status with green or yellow dot (connect.tsx:112-119)
- [x] Private API footer with lock icon explaining what needs it (connect.tsx:122-128)
- [x] Password stays bulleted until the reveal button is clicked (primitives.tsx:261-339; apps/desktop/app.test.tsx:151-169)

### Sidebar
- [x] Search box with icon, placeholder "Search", clear button when non-empty (sidebar.tsx:529-553)
- [x] Search: Escape clears, Down focuses the first result (sidebar.tsx:540-549)
- [x] Search debounced 250 ms, fires with 2+ chars of text or any operator (sidebar.tsx:390-409)
- [x] Search tips panel for a plain-text query with no matches (sidebar.tsx:288-299, 434)
- [x] "No results for \"<query>\"" note (sidebar.tsx:457)
- [x] "No conversations yet" when empty and online (sidebar.tsx:458)
- [x] Compose button opens NewChat (sidebar.tsx:555)
- [x] Pinned chats as a wrapped row of 92 px cells above a divider; divider only if unpinned rows exist (sidebar.tsx:560-578)
- [x] Pinned cell: 60 px avatar, 2 px accent ring when selected, animated 16 px unread badge (sidebar.tsx:209-231)
- [x] Pinned cell label: full title for groups, first name for 1:1 (sidebar.tsx:233-235)
- [x] Row: 8 px unread dot fading in and out, hidden when selected (sidebar.tsx:112-159)
- [x] Row: 44 px avatar, bold title, muted bell and/or silenced moon, last-activity date, 2-line preview (sidebar.tsx:160-171)
- [x] "Typing…" preview in accent when not selected (sidebar.tsx:117, 170)
- [x] Selection highlight, hover and press washes only when unselected, keyboard focus ring (sidebar.tsx:142-148)
- [x] Row keys: Enter/Space select, Down/Up move the cursor (sidebar.tsx:129-133)
- [x] Right-click a row opens its menu at the pointer (sidebar.tsx:126-127, 191-193)
- [x] Right-click the empty sidebar opens "New message" (shortcut N) (sidebar.tsx:436-443)
- [x] Row menu: Open conversation (pinned strip only), Pin/Unpin, Hide alerts/Show alerts, Send read receipts/Read without receipts, Mark as read/unread (Shift+Cmd+U), Show details (Cmd+I), Export conversation…, separator, Delete conversation (danger) (sidebar.tsx:79-100)
- [x] Delete confirm: `Delete "<title>"?`, body about removal syncing across devices, action "Delete", danger (sidebar.tsx:102-110)
- [x] Preview text: "New group"/"New conversation", "<who> unsent a message", group event text, attachment labels (Audio message, Photo, Video, file name), group sender prefix (sidebar.tsx:54-77)
- [x] Search results: "Messages" header, rows with chat title, date, 2-line preview; click jumps into the thread (sidebar.tsx:252-284, 447-456, 483-485)
- [x] List virtualized (only rows near the viewport exist) (sidebar.tsx:25-26, 462-464, 580-599)
- [x] Clicking a partially visible row never scrolls the list (sidebar.tsx:339-349; apps/desktop/app.test.tsx:93-112)
- [x] Footer: status dot and label (host, "Connecting…", "Offline, retrying…", plus "· N message(s) waiting"), settings gear (sidebar.tsx:240-250, 601-617)

### Switcher
- [x] Cmd/Ctrl+K opens it top-center, 480 px wide (switcher.tsx:11, 46, 62)
- [x] Autofocused input "Jump to a conversation" (switcher.tsx:94-96)
- [x] Up to 8 fuzzy results, 52 px rows, 32 px avatar, title and preview (switcher.tsx:12-13, 52)
- [x] Down/Up and hover move the highlight; Enter or click opens and closes (switcher.tsx:98-105, 117-118)
- [x] Escape or click outside closes (switcher.tsx:65, 103)
- [x] "No matching conversations." (switcher.tsx:114)
- [x] Highlight resets to 0 when the query changes (switcher.tsx:54)

### New chat
- [x] Header "New message" and "Cancel (Esc)" (new-chat.tsx:124-126)
- [x] Recipient chips in a "To:" row, each removable (new-chat.tsx:145-172)
- [x] Input "Name, phone number or email"; Backspace on empty removes the last chip (new-chat.tsx:178-183)
- [x] Suggestions from contacts and existing 1:1 participants by name or address substring, max 8 (new-chat.tsx:61-79)
- [x] "Message <address>" fallback for a valid phone or email with no match (new-chat.tsx:11-13, 193-221)
- [x] Address normalization: email lowercased and trimmed, phone digits with leading + (new-chat.tsx:15-17)
- [x] Empty state "Who is this going to?" / "Type a name, phone number or email above." (new-chat.tsx:222-227)
- [x] Draft placeholder "iMessage" (or "Add someone first"), 1 to 6 rows (new-chat.tsx:255-257)
- [x] Send enabled with a draft and at least one recipient, else dimmed to 0.5 (new-chat.tsx:106, 275-278)
- [x] Sending creates the chat and closes the screen; failure keeps it open (new-chat.tsx:94-104)
- [x] Rust only: takes pasted, dropped and opened files and sends the text alone; once the conversation is there they wait under its field in a row of their own, which takes 100, with "Send Files" and "Discard"; Return and Send leave them alone, and what goes over the limit stays in New Message with a count
- [x] Rust only: a message that waits for the answer, or got none, stays in New Message with its recipients, text and files until it has its conversation or is cancelled; a lost answer says that the text may already have been sent
- [x] Rust only: when the account or the server changes, or no account is named any more, files that wait in a conversation are a new message of their own again, for the same people and with the reason; "Show" in New Message goes from one to the next. A picture pasted in New Message leaves the disk when it is cancelled, removed or discarded, its conversation is deleted, or it could not be written whole. While files are shown under the field, an error stands above the field instead of in a toast

### Scheduled sends UI
- [x] Row with clock icon, text, "Sends at <time>" (scheduled.tsx:27-31)
- [x] "Cancel send" button (scheduled.tsx:32)
- [x] Nothing rendered when the chat has none (scheduled.tsx:41)
- [x] Rust only: the server schedules a text alone, so Send Later is not offered while the draft has an attachment
- [x] Right-click the send button opens the schedule menu when ready and supported (composer.tsx:167-190, 435)
- [x] Options "Send in 1 hour", "Send tonight at 20:00", "Send tomorrow at 09:00", "Send at…" (composer.tsx:176-187)
- [x] Custom panel placeholder "HH:MM, tomorrow HH:MM, or YYYY-MM-DD HH:MM", Escape or click outside closes, errors inline (composer.tsx:463-488)

### Confirm dialogs
- [x] Full-window #00000080 scrim with a 340 px card (confirm.tsx:36, 44)
- [x] Enter confirms; Escape or click outside cancels (confirm.tsx:33-34, 39)
- [x] Fade in 0.18 s, out 0.12 s, stays mounted through the exit (confirm.tsx:19, 27)
- [x] "Cancel" plus the action (danger or primary) (confirm.tsx:57-63)

### Context menus
- [x] Anchored at the pointer, corner flips for placement and alignment (menus.tsx:18-22)
- [x] Focused on open; Escape closes; Down/Up wrap through items; Home/End; Enter/Space activates (menus.tsx:35-37, 60-70)
- [x] Click outside closes (menus.tsx:59)
- [x] Item kinds: separator, header, note, tapback row, item with icon, label, shortcut, danger, disabled, hover (menus.tsx:84-137)
- [x] Tapback-only menu drops min width and uses pill radius (menus.tsx:33, 74, 76)
- [x] Tapback row: six 30 px circles, current reaction highlighted (menus.tsx:11, 143-198)
- [x] Tapback tooltip: label plus shortcut 1 to 6, 600 ms delay (menus.tsx:13-15, 192-193)

### Keyboard shortcuts
- [x] Escape closes the topmost overlay in order: menu, confirm, switcher, new chat, info panel, settings (app.tsx:316-323)
- [x] Cmd/Ctrl+N new chat (app.tsx:331)
- [x] Cmd/Ctrl+K switcher (app.tsx:332)
- [x] Cmd/Ctrl+F focus sidebar search (app.tsx:333)
- [x] Cmd/Ctrl+I toggle details (app.tsx:334)
- [x] Cmd/Ctrl+, settings (app.tsx:335)
- [x] Cmd/Ctrl+Shift+U mark unread (app.tsx:336-337)
- [x] Cmd/Ctrl+] or Cmd/Ctrl+Shift+Down next conversation, wrapping (app.tsx:282-291, 338)
- [x] Cmd/Ctrl+[ or Cmd/Ctrl+Shift+Up previous conversation, wrapping (app.tsx:339)
- [x] Cmd/Ctrl+1..6 tapback on the newest incoming reactable message, when reactions are supported (app.tsx:340-344)
- [x] Pinned cell: Enter/Space select, Right/Down and Left/Up move (sidebar.tsx:186-190)
- [x] Composer: Escape clears reply then edit; Up on an empty draft edits my last message within 15 minutes; Cmd/Ctrl+Shift+V pastes attachments (composer.tsx:422-429)
- [x] Lightbox: Escape closes, Cmd/Ctrl+C copies, Left or k previous, Right or j next, wrapping (lightbox.tsx:87-90)
- [x] GIF picker and schedule panel: Escape closes (gif-picker.tsx:197; composer.tsx:465-466)
- [x] Enter/Space activate header identity, rows, participant copy, map link (header.tsx:182-184, 252-254, 306-308; location.tsx:95-96)
- [x] Shortcut labels per platform: "⇧⌘K" on macOS, "Ctrl+Shift+K" elsewhere (context.ts:89-93)

### Theme and theme.json
- [x] Apple dark palette baked in (theme.ts:2-37)
- [x] `~/.config/messages/theme.json` polled every second and applied live (matugen) (live-theme.ts:9, 16-42)
- [x] Only `#rrggbb` / `#rrggbbaa` values for known tokens accepted (theme.ts:48, 70-77)
- [x] Derived tokens when absent: selected, imessage, tapbackMine, unread, focusRing from accent; soft and wash blends; receivedText from text; offline from danger (theme.ts:51-67)
- [x] Missing or unreadable file resets to defaults (live-theme.ts:22-28)
- [x] A theme change repaints everything (app.tsx:131-133, 145, 151)
- [x] `MESSAGES_FONT` overrides the font; default "SF Pro Text" on macOS, "Noto Sans" elsewhere (theme.ts:85)
- [x] Emoji family named only on macOS; on Linux emoji reach the colour font by per-glyph fallback (theme.ts:99; CLAUDE.md gpuix rules)

### Motion
- [x] Durations: fast 0.12 s, base 0.18 s, panel 0.28 s (motion.tsx:8-15)
- [x] Easing: EASE_OUT (0.23, 1, 0.32, 1), EASE_IN_OUT (0.77, 0, 0.175, 1), EASE_DRAWER (0.32, 0.72, 0, 1) (motion.tsx:18-25)
- [x] Presence: exiting elements stay mounted for their exit and keep their last content (motion.tsx:31-59)
- [x] Fade and Reveal (height plus opacity, content clipped, no reflow) (motion.tsx:62-106)

### Toasts
- [x] Error toast for 6 s after `error` appears, then `clear_error`; suppressed while settings are open (app.tsx:217-225, 308)
- [x] Rises from 64 to 72 px above the bottom while fading in, centered, non-interactive pill, max 480 px (app.tsx:49-51, 388-417)

### Header
- [x] "Catch me up" sparkles button, disabled while loading (header.tsx:100)
- [x] Summary card top-right: "Summarizing…", error in danger colour, or the summary (header.tsx:101-138)
- [x] Scope: everything since my last sent message, else the last 50 (header.tsx:34-42)
- [x] Attachments become "[attachment]"; only sender, text, date, fromMe sent (header.tsx:45-52)
- [x] Switching chats aborts the request and closes the card (header.tsx:67-71)
- [x] Title and 30 px avatar (header.tsx:206, 209)
- [x] Subtitle: group names; named 1:1 addresses joined by " · " plus service; unnamed "iMessage" or "Text message"; " · Sharing location" when Find My matches (header.tsx:151-158)
- [x] Silenced moon next to the title (header.tsx:212)
- [x] Click or Enter/Space on the identity toggles details; right-click opens the chat menu (header.tsx:180-187)
- [x] FaceTime video button when supported and not a group (header.tsx:217)
- [x] Info button "Show details (⌘I)" / "Hide details (⌘I)" (header.tsx:219-226)

### Details panel
- [x] "Details" title and close button (header.tsx:537-538)
- [x] Opening and closing drives the store's Find My stream and poll (header.tsx:516-519)
- [x] 72 px avatar, title, "<N> people · <service>" or the service (header.tsx:545-550)
- [x] Rows: Pin/Unpin, Hide alerts/Show alerts, Read without receipts/Send read receipts, Mark as unread (Shift+U) (header.tsx:555-563)
- [x] "People" for groups, "Contact" for 1:1 (header.tsx:570)
- [x] Participant row: 28 px avatar, name, one line per merged address when named (header.tsx:326-333)
- [x] Participant menu: "Copy address"; with group management "Remove <name>", disabled at 2 or fewer (header.tsx:280-293)
- [x] Inline remove button when managing and more than 2 participants (header.tsx:335-337)
- [x] Location card under "Location" per matched participant (header.tsx:576-582)
- [x] "Find My needs the Mac agent (see README)" when unavailable (header.tsx:586-588)
- [x] Photos and files section hidden with no media and no older pages (header.tsx:459)
- [x] Gallery: 3-column square thumbnails, auto-fetched under 25 MB, 3 loads at a time, click opens the lightbox (header.tsx:355-417)
- [x] Gallery files with icon, "Audio message" or name plus size; click downloads and opens (header.tsx:427-444)
- [x] "Load older" / "Loading…" (header.tsx:483-485)
- [x] Add participant field "Phone number or email" with "Add"; rename field with "Rename" (disabled when unchanged) (header.tsx:596-605)
- [x] "Export conversation…" / "Exporting…" (header.tsx:615-620)
- [x] "Leave conversation" for manageable groups with a confirm (`Leave "<chat>"?`, "Leave") (header.tsx:506-513, 621)
- [x] "Delete conversation" with a confirm (header.tsx:622)
- [x] Panel scrolls independently of the thread (apps/desktop/app.test.tsx:214-246)

### Composer
- [x] Draft per conversation from the store (composer.tsx:114, 419)
- [x] Reply banner "Replying to yourself/<name>/message" with quote or "Attachment", close clears (composer.tsx:252-261)
- [x] Edit banner "Editing" with the body, close clears (composer.tsx:262-264)
- [x] Banners keep their content while collapsing out (composer.tsx:121-122)
- [x] Attach menu: "Choose files…" (multi-select picker), "Paste from clipboard" (Shift+V), "Type a path…" (composer.tsx:231-236)
- [x] Picker failure falls back to the typed path field (composer.tsx:210-217)
- [x] Path field "Path to a file, for example ~/Pictures/photo.jpg", `~` expands, "Add file" and "Cancel" (composer.tsx:203-208, 267-269)
- [x] Staged attachments: 56 px thumbnails for images, chips for files, each removable (composer.tsx:58-79, 272-279)
- [x] Rust only: a pasted image is written to the attachment cache when it is pasted; the draft cannot be sent while one is being written or failed, nor while the clipboard is read or the file picker is open
- [x] Rust only: at most 100 attachments in a message, and no folders; what is left out is said. More than eight scroll above the field
- [x] Rust only: a file opened or dropped while no conversation is open is refused with a message
- [x] "Nothing to attach on the clipboard" for 2.5 s (composer.tsx:129, 147-151, 222)
- [x] Send sends text and every staged attachment, resets the effect (composer.tsx:158-165)
- [x] GIF button only with Klipy configured (composer.tsx:307-326)
- [x] Effect picker when effects are supported and the chat is iMessage: "No effect" plus 13 effects (composer.tsx:32-46, 327-384)
- [x] SMS: placeholder "Text message", green send button, no effects; iMessage: "iMessage", accent (composer.tsx:135-136, 327, 412)
- [x] Send icon is a check while editing; dimmed and inert when not ready (composer.tsx:134, 444-451)
- [x] Scheduled list for the chat above the composer (composer.tsx:251)
- [x] Autofocus on mount and on chat, reply or edit change; 1 to 8 auto-growing rows (composer.tsx:138-140, 413-414)

### GIF picker
- [x] 300x340 panel above the GIF button, fades in (gif-picker.tsx:10-11, 153-154)
- [x] "Search KLIPY" placeholder, autofocused, Escape closes (gif-picker.tsx:192-198)
- [x] Search debounced 300 ms, Enter commits (gif-picker.tsx:13, 89-92, 195)
- [x] Empty query: Favorites then Trending; otherwise results only (gif-picker.tsx:83-84, 205-240)
- [x] "No GIFs for \"<term>\"" and "Loading…" (gif-picker.tsx:216-223)
- [x] 3 columns, 84 px cells, heart toggle per cell (gif-picker.tsx:12, 46-67, 208, 227)
- [x] Choosing closes, downloads and sends the GIF (gif-picker.tsx:147-150)
- [x] Click outside closes (gif-picker.tsx:157)
- [x] Favorite previews load from cache offline (gif-picker.tsx:85-86, 131-143, 210)

### FaceTime banner
- [x] Top-right, 12 px offset, only while a call exists (facetime.tsx:9-13, 28-33)
- [x] Caller or "Unknown caller" (facetime.tsx:14)
- [x] Status lines: "Incoming FaceTime", "Incoming FaceTime, answer on your Mac", "Answering on the Mac and creating a link…", "Link ready. The Mac leaves the call about 15 seconds after you join.", "Call ended", or the error / "Could not answer" (facetime.tsx:15-26)
- [x] Icon in danger colour when failed (facetime.tsx:51)
- [x] Buttons: "Answer in browser", "Join", "Decline", dismiss (facetime.tsx:56-71)

### Location card
- [x] 256x256 OSM tile at zoom 15, rounded (location.tsx:5-6, 70-72)
- [x] 12 px accent pin with 2 px white border (location.tsx:7-8, 21-43)
- [x] Refetched when address or coordinates change (location.tsx:48-59)
- [x] Label or lat/lon to 4 decimals, relative time (location.tsx:61, 90)
- [x] "Open in maps" opens OSM at zoom 16 (location.tsx:16-19, 92-101)

### Thread
- [x] Virtualized, bottom-aligned, follows the tail on new messages (thread.tsx:830-836)
- [x] Only rows in the painted range step GIFs (thread.tsx:837-840, 868)
- [x] Loads older when within 3 rows of the top and more exist, once per list change (thread.tsx:664, 707-709, 841-844)
- [x] Empty state: 64 px avatar, "iMessage"/"Text message", "Send the first message below." (thread.tsx:766-779)
- [x] "Loading earlier messages…" row while paging (thread.tsx:858-863)
- [x] Date separators after an hour gap (thread.tsx:118; format.ts:43-46)
- [x] Same author within 60 s forms a run; position first/middle/last/single drives corners, tail and avatar (thread.tsx:32, 48, 67-71, 128-166)
- [x] 2 px gap inside a run, 10 px between runs; 28 px avatar and 54 px time gutters (thread.tsx:53-57, 438)
- [x] Groups: sender name above a run's first bubble, avatar on its last (thread.tsx:152, 443-471)
- [x] Replies to the same message share one quote on the run's first row (thread.tsx:103-130; thread.test.ts:18-35)
- [x] Group event and unsent captions (thread.tsx:73-89)
- [x] Receipts: why a send ended, in the store's words, "Sending…"/"Waiting for connection…", "Read <time>", then Notified / Delivered Quietly / "<name> has notifications silenced" / Delivered / Sent / "Sent as text message" on my last message (thread.tsx:135-150; thread.test.ts:38-60)
- [x] "Notify Anyway" when focus status is supported (thread.tsx:540-548)
- [x] Failed row: 12 px red alert icon and red receipt (thread.tsx:534-539)
- [x] Typing bubble: 3 dots, one lit, stepping every 400 ms; avatar in groups (thread.tsx:65, 592-623)
- [x] Rows newer than 5 s before open fade in; older paint instantly (thread.tsx:62, 563-568, 668, 879)
- [x] Timestamp column on hover (thread.tsx:472-478, 553-559)
- [x] Double-click (or two clicks within 400 ms) opens the tapback picker; right-click opens the message or attachment menu (thread.tsx:354-362, 411-425, 493-495)
- [x] Jump to a message scrolls with a -96 px offset and highlights it for 2.2 s, paging up to 12 times to find it (thread.tsx:440, 720-758)
- [x] Search result opens the conversation and jumps (thread.tsx:761-764)
- [x] "N reply"/"N replies" opens the reply thread panel with "Back", "Thread", root and replies (thread.tsx:509-517, 781-826)
- [x] "Edited" label; "Sent with <Effect>" label (thread.tsx:532-533, 571-589)
- [x] Inline translation: "Translating…", error or text, toggled from the menu (thread.tsx:502-508, 673-699)
- [x] Reply quote: sender, text or "Attachment", "Click to load it" when not loaded; click jumps (thread.tsx:256-282)
- [x] Tapback pills: up to 3, glyph plus count, -6 px overlap, mine vs others colour; late pills fade in; right-click lists who reacted (thread.tsx:64, 173-254)

### Message and attachment menus
- [x] Message: tapbacks, Try again (failed), Reply, Copy, Translate/Hide translation, Open link per link, Open attachment, Copy image/Copy file, Edit (15 min, no attachments), Undo send (2 min, danger) gated on fromMe, iMessage and capabilities (thread.tsx:49-50, 284-317)
- [x] Attachment: Open, Reply, Copy image/Copy file, Copy file name, Undo send (thread.tsx:328-349)

### Bubbles
- [x] Corner radius tight at joined edges, full at run ends, mirrored for mine (thread.tsx:158-166)
- [x] Long unbroken runs (33+ chars) get U+200B every 16 chars so they wrap (bubble.tsx:30, 52-59)
- [x] Rich runs: bold, italic, underline and links underlined, strikethrough, mentions and links in accent (white on sent) (bubble.tsx:560-594)
- [x] Effects `big` 22/28 and `small` 11/15 (bubble.tsx:560-563)
- [x] Emoji-only (up to 3) at 40/48 with no bubble (bubble.tsx:955-957, 1044-1049)
- [x] Subject line bold, once (bubble.tsx:1009, 1053-1055, 1080-1085)
- [x] Fill: iMessage blue or SMS green for mine, grey received (bubble.tsx:1027-1029)
- [x] Text, attachments and links split into ordered blocks with their own surfaces (bubble.tsx:948-1012)
- [x] Tail 14x16 only on the message's last block at a run end (bubble.tsx:36-37, 379-388, 1058-1059)
- [x] Picture tail uses the photo's own corner cut instead of a flat nub (bubble.tsx:222-239, 397-423)

### Attachments
- [x] Images auto-download up to 25 MB; larger show "Click to download (<size>)", "Loading…", "Could not load. Click to retry." (bubble.tsx:14, 80, 130)
- [x] Image box capped 320x420, 4:3 when size unknown, corrected from the file header (bubble.tsx:19-25, 67-85)
- [x] Images with a long edge over 840 px get a downscaled, uprighted preview (bubble.tsx:23, 86-101, 153-193)
- [x] Click opens the lightbox (bubble.tsx:111)
- [x] 2+ photos form one grid: 2 side by side, 3 one wide over two, 4 as 2x2, "+N" on the last, 2 px gaps, outer corners only rounded, 512 px square tiles, hover 0.94 (bubble.tsx:31-34, 196-214, 250-362)
- [x] Video: auto-download up to 60 MB, poster at 0.5 s sized from the message's dimensions, 44 px play overlay, m:ss duration until the poster loads, click opens externally (bubble.tsx:15, 26, 665-770)
- [x] Audio: 40 px pill with play/stop, playing state polled every 400 ms, m:ss or "Audio message", "Transcribe"/"Transcribing…"/error, transcript below (bubble.tsx:782-845, 910-912)
- [x] Stickers: `isSticker` or `stickerFor`, 110 px wide, no bubble or tail, always downloaded (bubble.tsx:16, 647-658, 915-917, 1023)
- [x] GIF attachments (`image/gif`) animate; others are stills (bubble.tsx:105, 115)
- [x] File pill: icon, name, size, max 320 px, click downloads and opens (bubble.tsx:440-458)
- [x] Link preview card 280x150 with 2-line title and site or host; bare URL card otherwise; preview box reserved before the image loads; URL match ignores protocol, trailing slash, case; click opens (bubble.tsx:17-18, 483-486, 847-908)

### GIF animation
- [x] Never hand the renderer an animated image that repaints every frame (gif.tsx:6-14)
- [x] Delays under 20 ms clamped to 100 ms (gif.tsx:23-24, 41)
- [x] Fewer than 2 frames paints as a still (gif.tsx:57)
- [x] One clock per file shared by every copy, running only while someone watches, only for rows in the painted range (gif.tsx:82-128, 191, 206)
- [x] No blank first loop: the still shows until frames are ready (gif.tsx:136, 142-175, 207-208)

### Lightbox
- [x] Every visible image in the loaded thread, in date order (lightbox.tsx:23-31)
- [x] Fade in 0.18 s, out 0.12 s (lightbox.tsx:14, 81)
- [x] 48 px margin, 40 px caption, fit preserving aspect, 4:3 when unknown (lightbox.tsx:11-12, 71-77)
- [x] Fetches the file on switch; "Loading…" / "Could not load." (lightbox.tsx:50-55, 119)
- [x] Caption name and size (lightbox.tsx:122-125)
- [x] Copy ("Copied" for 1.5 s), Open, Close; click outside closes; #000000e6 backdrop (lightbox.tsx:36-48, 95, 103-154)

### Icons and avatars
- [x] Lucide icons tinted to a paint colour, stroke 1.5 (strong 2.0), filled heart variant (icons.tsx:59-153)
- [x] Avatar: group photo, clustered group avatar (up to 4), person photo, or gradient monogram; monogram hidden under 18 px; person icon for "#" (primitives.tsx:108-196)
- [x] IconButton 28 px hit area with 600 ms tooltip; Button primary, secondary, danger; disabled 0.4 (primitives.tsx:20-83, 209-252)

### CLI flags and env vars
- [x] `messages` runs against config.json; `MESSAGES_DEMO=1` on fixtures (apps/desktop/app.tsx:1-6)
- [x] `MESSAGES_FRAME_OVERLAY=full` frame-time readout (apps/desktop/app.tsx:29-30) (behind `--features frame-overlay`)
- [x] `GPUIX_BACKGROUND=1` opens without focus; keep the same name or document the rename (apps/desktop/app.tsx:28)
- [x] `MESSAGES_FONT` (theme.ts:85)
- [x] `bun run screenshot` equivalent: demo data, composer ready, animation clock paused, PNG to `screenshots/messages.png` (apps/desktop/screenshot.ts:4-25): `scripts/screenshot.sh`, macOS renders offscreen with Metal (`--features screenshot`, `MESSAGES_SCREENSHOT=<png>`), Linux runs `scripts/linux-headless.sh`

### UI behaviour covered by tests (apps/desktop/app.test.tsx)
- [x] Opens on the most recent conversation with a "Read " receipt (app.test.tsx:38-50)
- [x] Send shows the fixture's canned reply (app.test.tsx:52-63)
- [x] Switching chats updates title and thread (app.test.tsx:65-75)
- [x] Delivered Quietly with Notify Anyway flips to Notified (app.test.tsx:77-91)
- [x] Pinned avatar click opens its conversation (app.test.tsx:114-133)
- [x] Full new-chat flow opens the new thread (app.test.tsx:135-149)
- [x] Reply quote opens the "Thread" view with "1 reply" and Back (app.test.tsx:171-194)
- [x] Info panel opens and animates out before unmounting (app.test.tsx:196-212)
- [x] Gallery shows "Photos and files" (app.test.tsx:248-263)
- [x] Reply from the menu shows the banner, sending clears it (app.test.tsx:265-282) (the reply is set through the store; the bubble's menu itself is thread code)

## Better than TS

- [x] Linux client-side decorations: nd draws the toolbar row as the title bar (drag, double click to maximize) with the window controls the compositor offers, none under Hyprland (`docs/rust-architecture.md`)
- [x] App id `dev.formalsnake.messages`, shipped `dev.formalsnake.messages.desktop` (`StartupWMClass` the same) and icon, so Hyprland rules and GNOME's dock group and show it (`tests/cold_start.rs` reads the window's class in Hyprland; the old `es.canarycoders` id is only migrated from)
- [x] Per-view invalidation: a `StoreEvent` notifies only the entities watching it (sidebar row, bubble, header, composer) instead of re-rendering the whole tree; the sidebar, header and thread are cached views and settled bubbles are cached at their measured height, so a GIF frame re-renders one bubble
- [x] GIFs decoded once per shared file and stepped by a clock that notifies only the bubbles showing it, with no React rebuild per frame and no ffmpeg frame dump
- [x] Stills (previews, tiles, tail cuts, avatars) derived in process with the `image` crate; HEIF and video posters in nd's decode helper; no ffmpeg
- [x] Drag files onto the window to attach them (TS has no drop target): nd's window drop arrives as `SystemEvent::FileDrop` and attaches to the open chat (code and nd-system's drop test; not driven by a real drag)
- [x] No system TLS: rustls everywhere, so the Linux build needs no OpenSSL (`cargo tree --target all -i openssl-sys`, `openssl` and `native-tls` find nothing)
- [ ] Performance budget from `docs/rust-architecture.md` met and measured: cold start under 150 ms, chat switch and keystroke under one frame, idle CPU about 0% (measured with `MESSAGES_TRACE=1`: switch and keystroke under 1 ms, idle 0%; first paint 150 to 178 ms on macOS and thread rows at 187 to 241 ms, so cold start is still over)
- [x] Stills decoded at the size they are shown, off the UI thread and cached per path and size (`stills.rs`): no aliased thumbnails, and a 320 px photo holds about 1.2 MB instead of a full-size texture
- [x] Colour emoji on Linux everywhere (bubbles, tapbacks, sidebar previews): nd's text system sends emoji presentation text to the colour emoji font itself, so cosmic-text's fallback order no longer matters (nd-gpui patch 0013, checked in the emoji picker capture on g815)
