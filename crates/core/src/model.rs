//! Field names serialize in camelCase, matching the format already on disk
//! from earlier installs (state.json and config.json).

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Epoch milliseconds, the unit for every timestamp in this model.
pub type Millis = i64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Service {
    #[default]
    #[serde(rename = "iMessage")]
    IMessage,
    #[serde(rename = "SMS")]
    Sms,
    #[serde(rename = "RCS")]
    Rcs,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Handle {
    /// E.164 phone number or email address.
    pub address: String,
    pub service: Service,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Local file path or data URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Contact {
    pub id: String,
    pub name: String,
    pub addresses: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TapbackKind {
    Love,
    Like,
    Dislike,
    Laugh,
    Emphasize,
    Question,
    Emoji,
}

impl TapbackKind {
    /// The six named tapbacks in picker and Cmd+1..6 order.
    pub const NAMED: [TapbackKind; 6] = [
        TapbackKind::Love,
        TapbackKind::Like,
        TapbackKind::Dislike,
        TapbackKind::Laugh,
        TapbackKind::Emphasize,
        TapbackKind::Question,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            TapbackKind::Love => "love",
            TapbackKind::Like => "like",
            TapbackKind::Dislike => "dislike",
            TapbackKind::Laugh => "laugh",
            TapbackKind::Emphasize => "emphasize",
            TapbackKind::Question => "question",
            TapbackKind::Emoji => "emoji",
        }
    }

    /// The reaction `emoji` stands for: a named tapback where one has that glyph, so a thumbs up
    /// picked among all emoji is the same one as in the quick row.
    pub fn for_emoji(emoji: &str) -> (TapbackKind, Option<String>) {
        match TapbackKind::NAMED.into_iter().find(|kind| tapback_glyph(*kind, None) == emoji) {
            Some(kind) => (kind, None),
            None => (TapbackKind::Emoji, Some(emoji.to_owned())),
        }
    }
}

/// How many reactions the quick row holds.
const QUICK_REACTIONS: usize = 6;

/// The glyphs of the quick row: the ones used most first, then the named tapbacks in their own
/// order. `mine` is the reaction already on the message, which always has a place, since
/// choosing it again is what takes it back. Without `any_emoji` only the named ones can be sent.
pub fn quick_reactions(counts: &HashMap<String, u32>, any_emoji: bool, mine: Option<&str>) -> Vec<String> {
    let named: Vec<&str> = TapbackKind::NAMED.into_iter().map(|kind| tapback_glyph(kind, None)).collect();
    let sendable = |glyph: &str| any_emoji || named.contains(&glyph);
    let mut others: Vec<&str> =
        counts.keys().map(String::as_str).filter(|glyph| any_emoji && !named.contains(glyph)).collect();
    others.sort_unstable();
    let mut row: Vec<&str> = named.iter().copied().chain(others).collect();
    row.sort_by_key(|glyph| std::cmp::Reverse(counts.get(*glyph).copied().unwrap_or(0)));
    row.truncate(QUICK_REACTIONS);
    if let Some(mine) = mine.filter(|mine| sendable(mine) && !row.contains(mine)) {
        row.pop();
        row.push(mine);
    }
    row.into_iter().map(str::to_owned).collect()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tapback {
    /// Guid of the reaction message itself, so a removal can find it.
    pub guid: String,
    pub kind: TapbackKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emoji: Option<String>,
    pub from_me: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<Handle>,
    /// The part of the message it is on.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub part: u32,
}

/// What an attachment the server gave no type for is called. Every consumer reads `mime` as a string.
pub const UNKNOWN_MIME: &str = "application/octet-stream";

fn unknown_mime() -> String {
    UNKNOWN_MIME.to_owned()
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Attachment {
    pub guid: String,
    pub name: String,
    /// An older cache write left a null mime on some entries; it reads back as UNKNOWN_MIME.
    #[serde(default = "unknown_mime", deserialize_with = "mime_or_unknown")]
    pub mime: String,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// The size was read from the file header, so a re-read must not put the server's EXIF-blind one back.
    #[serde(default, skip_serializing_if = "is_false")]
    pub measured: bool,
    pub is_sticker: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_path: Option<PathBuf>,
    pub hidden: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<f64>,
}

fn mime_or_unknown<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_else(unknown_mime))
}

/// iOS 18 text effects, from __kIMTextEffectAttributeName.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TextEffect {
    Big,
    Small,
    Shake,
    Nod,
    Explode,
    Ripple,
    Bloom,
    Jitter,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RichRun {
    pub text: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub bold: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub italic: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub underline: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub strike: bool,
    /// Href from __kIMLinkAttributeName, not from linkifying the text ourselves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// Address of the mentioned handle; the run text is the display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mention: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<TextEffect>,
}

/// A message body split the way Messages splits it, so a photo can sit between two lines.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum MessagePart {
    Text {
        runs: Vec<RichRun>,
    },
    Attachment {
        guid: String,
        /// Its index on the server, which counts parts that are not shown here too.
        #[serde(default, skip_serializing_if = "is_zero")]
        part: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DeliveryState {
    Sending,
    Sent,
    Delivered,
    Read,
    Failed,
}

/// `Unknown` covers a Focus the person does not share and anyone never asked about.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FocusStatus {
    Silenced,
    None,
    #[default]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum GroupEvent {
    Rename {
        title: String,
    },
    /// The sender added `who`.
    Join {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        who: Option<Handle>,
    },
    /// The sender removed `who`.
    Remove {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        who: Option<Handle>,
    },
    /// The sender left.
    Leave,
    /// The sender set another photo, or took it away.
    Photo,
    /// Something the server has no name for.
    Other,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reaction {
    pub target_guid: String,
    pub kind: TapbackKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emoji: Option<String>,
    pub removed: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub part: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UrlPreview {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_attachment_guid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site_name: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    pub guid: String,
    /// Client-side guid used while a send is in flight.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temp_guid: Option<String>,
    pub chat_guid: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    pub from_me: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<Handle>,
    pub date: Millis,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_delivered: Option<Millis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_read: Option<Millis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_edited: Option<Millis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_retracted: Option<Millis>,
    /// The recipient had a Focus on. Monterey and newer; absent from notification copies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_quietly: Option<bool>,
    /// "Notify Anyway" has already broken through that Focus.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notified: Option<bool>,
    pub service: Service,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub attachment_pending: bool,
    #[serde(default)]
    pub tapbacks: Vec<Tapback>,
    /// Set only when the attributed body carries formatting, a mention, a link attribute or attachment placement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parts: Option<Vec<MessagePart>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    /// Guid of the message this sticker was placed on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sticker_for: Option<String>,
    /// Expressive send style, for example com.apple.MobileSMS.expressivesend.impact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The `error` is that nobody knows: it may have arrived.
    #[serde(default, skip_serializing_if = "is_false")]
    pub unconfirmed: bool,
    #[serde(default)]
    pub is_audio: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_event: Option<GroupEvent>,
    /// Reactions arrive as messages; the store folds them into the target's `tapbacks` and never shows them as rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reaction: Option<Reaction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balloon_bundle_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url_preview: Option<UrlPreview>,
}

impl Message {
    /// Whether this is a send of mine the server has not confirmed: its row goes by our own guid.
    pub fn local(&self) -> bool {
        self.temp_guid.as_ref() == Some(&self.guid)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Chat {
    pub guid: String,
    pub identifier: String,
    /// chat.db's group_id, the id Messages.app's own pin list uses for a group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    pub service: Service,
    pub is_group: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default)]
    pub participants: Vec<Handle>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub muted: bool,
    /// false skips the read receipt; the local unread dot still clears. Absent means true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_receipts: Option<bool>,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub unread: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message: Option<Message>,
    pub last_activity: Millis,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduledMessage {
    pub id: String,
    pub chat_guid: String,
    pub text: String,
    pub send_at: Millis,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerInfo {
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub macos_version: Option<String>,
    /// Private API toggle on the server. Needs SIP disabled on the Mac.
    pub private_api: bool,
    /// The helper bundle is injected into Messages.app and talking to the server.
    pub helper_connected: bool,
    /// The generations of its API the server speaks. Empty before 2.0.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub api_versions: Vec<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icloud_account: Option<String>,
    /// The login of the newest iMessage chat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imessage_account: Option<String>,
    /// What the server itself says it can do. BlueBubbles does not say, so there it follows
    /// from the rest of this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub features: Option<ServerFeatures>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerFeatures {
    pub can: Capabilities,
    /// What is off, with the server's reason.
    pub off: Vec<FeatureOff>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FeatureOff {
    pub name: String,
    pub reason: String,
}

impl ServerInfo {
    /// The account to tell the server by. Some Macs name no iCloud account. The iMessage one is
    /// that of the newest iMessage chat, so another that signs in shows only once the newest is
    /// one of its own. Which of the two it came from is not part of the answer.
    pub fn account(&self) -> Option<&String> {
        self.icloud_account.as_ref().or(self.imessage_account.as_ref())
    }
}

impl ServerFeatures {
    /// Why the feature the settings call `name` is off.
    pub fn why_off(&self, name: &str) -> Option<&str> {
        self.off.iter().find(|off| off.name == name).map(|off| off.reason.trim()).filter(|reason| !reason.is_empty())
    }

    /// One line per reason, with the names of what is off for it.
    pub fn reasons(&self) -> Vec<String> {
        let mut lines: Vec<(&str, Vec<&str>)> = Vec::new();
        for off in &self.off {
            let reason = off.reason.trim().trim_end_matches('.');
            match lines.iter_mut().find(|(known, _)| *known == reason) {
                Some((_, names)) => names.push(&off.name),
                None => lines.push((reason, vec![&off.name])),
            }
        }
        let line = |(reason, names): (&str, Vec<&str>)| {
            let names = names.join(", ");
            if reason.is_empty() {
                format!("Off on the Mac: {names}.")
            } else {
                format!("{reason}. Off for now: {names}.")
            }
        };
        lines.into_iter().map(line).collect()
    }
}

/// What a server looks like: the Apple Account it names, and what tells its Mac from another.
/// Its address is no part of it, since a tunnel can lead to another Mac tomorrow, and neither
/// is the host name it reports, which follows the network.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerMarks {
    pub account: String,
    #[serde(flatten)]
    pub mac: MacMark,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MacMark {
    /// The SHA-256 of the certificate every connection to it was checked against.
    Certificate { certificate: String },
    /// The message at one row of its table. Enough to notice another one on a stable Mac with a
    /// single account, and no proof that it is the same: CLAUDE.md lists what goes unseen.
    Row { row: i64, guid: String },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Capabilities {
    pub send_text: bool,
    pub send_files: bool,
    pub new_chat: bool,
    pub reactions: bool,
    /// Any emoji, and not only the six named tapbacks.
    pub emoji_reactions: bool,
    pub typing: bool,
    pub read_receipts: bool,
    pub edit: bool,
    pub unsend: bool,
    pub replies: bool,
    pub effects: bool,
    pub rename_group: bool,
    /// Adding people to a group and removing them.
    pub group_members: bool,
    pub leave_group: bool,
    pub delete_chat: bool,
    pub mark_unread: bool,
    pub facetime: bool,
    pub scheduled_messages: bool,
    /// Reading a person's Focus, and breaking through it, both landed in Monterey.
    pub focus_status: bool,
    pub notify_anyway: bool,
    /// The server itself tells where people are in Find My, and draws maps.
    pub find_my: bool,
}

/// Leading integer of `macosVersion`, 0 when unknown.
pub fn macos_major(info: Option<&ServerInfo>) -> u32 {
    let version = info.and_then(|info| info.macos_version.as_deref()).unwrap_or("0");
    let digits: String = version.trim_start().chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().unwrap_or(0)
}

pub fn capabilities_for(info: Option<&ServerInfo>) -> Capabilities {
    if let Some(features) = info.and_then(|info| info.features.as_ref()) {
        return features.can;
    }
    let private_api = info.is_some_and(|info| info.private_api && info.helper_connected);
    let major = macos_major(info);
    // On macOS 26 the helper calls an IMChat edit selector that no longer exists,
    // which crashes Messages.app and drops the helper for 30 s, and its FaceTime
    // helper does not inject at all (bluebubbles-server#776).
    let before_26 = major < 26;
    // On macOS 27 every Focus lookup fails in the helper with "Selector not found!",
    // and the failed calls queue behind each other until the server stops answering.
    let before_27 = major < 27;
    let focus_status = private_api && major >= 12 && before_27;
    Capabilities {
        // Written before there is a server, it waits for one.
        send_text: true,
        send_files: true,
        new_chat: true,
        reactions: private_api,
        // A 1.x server refuses everything but the six names, and IMEmojiTapback came with Sequoia.
        emoji_reactions: private_api && major >= 15 && info.is_some_and(|info| info.api_versions.contains(&2)),
        typing: private_api,
        read_receipts: private_api,
        edit: private_api && before_26,
        unsend: private_api,
        replies: private_api,
        effects: private_api,
        rename_group: private_api,
        group_members: private_api,
        leave_group: private_api,
        delete_chat: true,
        mark_unread: private_api,
        facetime: private_api && before_26,
        scheduled_messages: info.is_some(),
        focus_status,
        notify_anyway: focus_status,
        find_my: false,
    }
}

pub fn handle_name(handle: &Handle) -> &str {
    match handle.name.as_deref().map(str::trim) {
        Some(name) if !name.is_empty() => name,
        _ => &handle.address,
    }
}

pub fn chat_title(chat: &Chat) -> String {
    if let Some(name) = chat.display_name.as_deref().map(str::trim).filter(|name| !name.is_empty()) {
        return name.to_owned();
    }
    if !chat.is_group {
        return chat.participants.first().map_or_else(|| chat.identifier.clone(), |h| handle_name(h).to_owned());
    }
    // Messages names an unnamed group by its people's first names: "Ana & Ben", "Ana, Ben & Cleo".
    let names: Vec<String> = chat.participants.iter().map(given_name).collect();
    match names.as_slice() {
        [] => chat.identifier.clone(),
        [one] => one.clone(),
        [rest @ .., last] if names.len() <= 4 => format!("{} & {last}", rest.join(", ")),
        _ => format!("{} & {} more", names[..3].join(", "), names.len() - 3),
    }
}

/// A contact's first name, or the whole address when the handle has no name.
pub fn given_name(handle: &Handle) -> String {
    match handle.name.as_deref().map(str::trim) {
        Some(name) if !name.is_empty() => name.split_whitespace().next().unwrap_or(name).to_owned(),
        _ => handle.address.clone(),
    }
}

pub fn delivery_state(message: &Message) -> DeliveryState {
    if message.error.is_some() {
        return DeliveryState::Failed;
    }
    if message.temp_guid.as_deref() == Some(message.guid.as_str()) {
        return DeliveryState::Sending;
    }
    if message.date_read.is_some() {
        return DeliveryState::Read;
    }
    if message.date_delivered.is_some() {
        return DeliveryState::Delivered;
    }
    DeliveryState::Sent
}

/// Whether the message can take a reaction or an inline reply. Both name it by its guid on the
/// server, so it has to be there, and only iMessage has either.
pub fn can_answer(message: &Message) -> bool {
    message.service == Service::IMessage
        && message.date_retracted.is_none()
        && !matches!(delivery_state(message), DeliveryState::Failed | DeliveryState::Sending)
}

/// Whether `kind` can be put on the message, or taken off it.
pub fn takes_reaction(message: &Message, kind: TapbackKind, capabilities: &Capabilities) -> bool {
    capabilities.reactions && (kind != TapbackKind::Emoji || capabilities.emoji_reactions) && can_answer(message)
}

/// The part of the message a reaction goes on: the attachment's, or for the message as a whole
/// the one that already has a reaction of mine, else the first.
pub fn reaction_part(message: &Message, attachment: Option<&str>) -> u32 {
    match attachment {
        Some(wanted) => message.parts.iter().flatten().find_map(|part| match part {
            MessagePart::Attachment { guid, part } if guid == wanted => Some(*part),
            _ => None,
        }),
        None => message.tapbacks.iter().find(|item| item.from_me).map(|item| item.part),
    }
    .unwrap_or(0)
}

pub fn is_visible_message(message: &Message) -> bool {
    message.reaction.is_none()
}

pub fn tapback_glyph(kind: TapbackKind, emoji: Option<&str>) -> &str {
    match kind {
        TapbackKind::Love => "\u{2764}\u{FE0F}",
        TapbackKind::Like => "\u{1F44D}",
        TapbackKind::Dislike => "\u{1F44E}",
        TapbackKind::Laugh => "\u{1F602}",
        TapbackKind::Emphasize => "\u{203C}\u{FE0F}",
        TapbackKind::Question => "\u{2753}",
        TapbackKind::Emoji => emoji.unwrap_or("\u{2764}\u{FE0F}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(macos: &str, private_api: bool, helper_connected: bool) -> ServerInfo {
        ServerInfo {
            version: "1.9.9".into(),
            macos_version: Some(macos.into()),
            private_api,
            helper_connected,
            ..ServerInfo::default()
        }
    }

    #[test]
    fn any_emoji_takes_a_v2_server_on_sequoia() {
        let v2 = |macos: &str, on: bool| ServerInfo { api_versions: vec![1, 2], ..info(macos, on, on) };
        assert!(capabilities_for(Some(&v2("15.0", true))).emoji_reactions);
        assert!(!capabilities_for(Some(&v2("14.7", true))).emoji_reactions);
        assert!(!capabilities_for(Some(&v2("27.0", false))).emoji_reactions);
        let v1 = capabilities_for(Some(&info("27.0", true, true)));
        assert!(v1.reactions && !v1.emoji_reactions);
    }

    #[test]
    fn the_quick_row_goes_by_use_and_falls_back_to_the_named_tapbacks() {
        let named: Vec<String> =
            TapbackKind::NAMED.into_iter().map(|kind| tapback_glyph(kind, None).to_owned()).collect();
        assert_eq!(quick_reactions(&HashMap::new(), true, None), named);

        let counts =
            HashMap::from([("\u{1F602}".to_owned(), 3), ("\u{1F525}".to_owned(), 5), ("\u{1F44D}".to_owned(), 1)]);
        let row = quick_reactions(&counts, true, None);
        assert_eq!(row, ["\u{1F525}", "\u{1F602}", "\u{1F44D}", "\u{2764}\u{FE0F}", "\u{1F44E}", "\u{203C}\u{FE0F}"]);
        let classic = quick_reactions(&counts, false, Some("\u{1F525}"));
        assert_eq!(
            classic,
            ["\u{1F602}", "\u{1F44D}", "\u{2764}\u{FE0F}", "\u{1F44E}", "\u{203C}\u{FE0F}", "\u{2753}"]
        );

        let mine = quick_reactions(&counts, true, Some("\u{1F389}"));
        assert_eq!((mine.len(), mine.last().map(String::as_str)), (6, Some("\u{1F389}")));
    }

    #[test]
    fn an_emoji_that_is_a_named_tapback_goes_out_as_one() {
        assert_eq!(TapbackKind::for_emoji("\u{1F44D}"), (TapbackKind::Like, None));
        assert_eq!(TapbackKind::for_emoji("\u{1F525}"), (TapbackKind::Emoji, Some("\u{1F525}".into())));
    }

    #[test]
    fn only_a_delivered_imessage_takes_a_reaction_or_a_reply() {
        let sent = Message { guid: "a".into(), ..Message::default() };
        assert!(can_answer(&sent));
        for message in [
            Message { service: Service::Sms, ..sent.clone() },
            Message { service: Service::Rcs, ..sent.clone() },
            Message { temp_guid: Some("a".into()), ..sent.clone() },
            Message { error: Some("refused".into()), ..sent.clone() },
            Message { date_retracted: Some(1), ..sent.clone() },
        ] {
            assert!(!can_answer(&message), "{message:?}");
        }
    }

    #[test]
    fn a_reaction_goes_on_the_attachments_part_or_where_mine_is_already() {
        let photo = |guid: &str, part| MessagePart::Attachment { guid: guid.into(), part };
        let mut message = Message { parts: Some(vec![photo("one", 1), photo("two", 3)]), ..Message::default() };
        assert_eq!(
            (
                reaction_part(&message, Some("two")),
                reaction_part(&message, Some("gone")),
                reaction_part(&message, None)
            ),
            (3, 0, 0)
        );
        message.tapbacks = vec![Tapback {
            guid: "t".into(),
            kind: TapbackKind::Love,
            emoji: None,
            from_me: true,
            sender: None,
            part: 1,
        }];
        assert_eq!((reaction_part(&message, Some("two")), reaction_part(&message, None)), (3, 1));
    }

    #[test]
    fn private_api_features_need_the_api_and_the_helper() {
        let off = capabilities_for(Some(&info("15.1", true, false)));
        assert!(!off.reactions && !off.typing && !off.read_receipts && !off.edit && !off.focus_status);
        assert!(off.scheduled_messages);
        let on = capabilities_for(Some(&info("15.1", true, true)));
        assert!(
            on.reactions
                && on.typing
                && on.read_receipts
                && on.edit
                && on.unsend
                && on.facetime
                && on.focus_status
                && on.mark_unread
        );
    }

    #[test]
    fn an_unnamed_group_is_titled_by_first_names() {
        let person = |name: Option<&str>, address: &str| Handle {
            address: address.into(),
            service: Service::default(),
            name: name.map(Into::into),
            avatar: None,
        };
        let group = |people: Vec<Handle>| Chat { is_group: true, participants: people, ..Chat::default() };
        let (ana, ben) = (person(Some("Ana Ruiz"), "a@x"), person(Some("Ben Okafor"), "b@x"));
        let (cleo, dan) = (person(Some("Cleo"), "c@x"), person(None, "+14155550100"));
        assert_eq!(chat_title(&group(vec![ana.clone(), ben.clone()])), "Ana & Ben");
        assert_eq!(
            chat_title(&group(vec![ana.clone(), ben.clone(), cleo.clone(), dan.clone()])),
            "Ana, Ben, Cleo & +14155550100"
        );
        assert_eq!(
            chat_title(&group(vec![ana.clone(), ben.clone(), cleo, dan, ana.clone()])),
            "Ana, Ben, Cleo & 2 more"
        );
        let named = Chat { display_name: Some("Family".into()), ..group(vec![ana.clone(), ben]) };
        assert_eq!(chat_title(&named), "Family");
        assert_eq!(chat_title(&Chat { participants: vec![ana], ..Chat::default() }), "Ana Ruiz");
    }

    #[test]
    fn edit_and_facetime_are_off_on_macos_26_and_focus_needs_monterey() {
        let tahoe = capabilities_for(Some(&info("26.0.1", true, true)));
        assert!(!tahoe.edit && !tahoe.facetime);
        assert!(tahoe.unsend && tahoe.focus_status);
        assert!(!capabilities_for(Some(&info("27.0", true, true))).focus_status);
        let big_sur = capabilities_for(Some(&info("11.7", true, true)));
        assert!(!big_sur.focus_status && big_sur.edit);
        let none = capabilities_for(None);
        assert!(!none.scheduled_messages && !none.reactions);
    }
}
