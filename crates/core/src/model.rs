//! Field names serialize in camelCase, matching the format already on disk
//! from earlier installs (state.json and config.json).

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
}

/// What an attachment the server gave no type for is called. Every consumer reads `mime` as a string.
pub const UNKNOWN_MIME: &str = "application/octet-stream";

fn unknown_mime() -> String {
    UNKNOWN_MIME.to_owned()
}

fn is_false(value: &bool) -> bool {
    !*value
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
    Text { runs: Vec<RichRun> },
    Attachment { guid: String },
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
    Rename { title: String },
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
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reaction {
    pub target_guid: String,
    pub kind: TapbackKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emoji: Option<String>,
    pub removed: bool,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icloud_account: Option<String>,
    /// User and host name of the Mac.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub computer: Option<String>,
}

impl ServerInfo {
    pub fn identity(&self) -> ServerIdentity {
        ServerIdentity { account: self.icloud_account.clone(), computer: self.computer.clone() }
    }
}

/// Whose messages a server sends: an account on a Mac. Its address is no part of that,
/// since a tunnel can lead to another Mac tomorrow.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerIdentity {
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub computer: Option<String>,
}

/// How the server there is now compares to the one something was meant for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Likeness {
    Same,
    Other,
    /// Nobody wrote down enough about the one it was meant for.
    Untold,
    /// The one there is now does not say enough.
    Silent,
}

impl ServerIdentity {
    /// `here` against this one, for which both have to name the Mac.
    pub fn compare(&self, here: &Self) -> Likeness {
        let mac = |identity: &Self| identity.computer.as_deref().map(mac_name);
        match (mac(self), mac(here)) {
            (None, _) => Likeness::Untold,
            (_, None) => Likeness::Silent,
            (Some(then), Some(now)) if then != now => Likeness::Other,
            _ => match (&self.account, &here.account) {
                (then, now) if then == now => Likeness::Same,
                (None, _) => Likeness::Untold,
                (_, None) => Likeness::Silent,
                _ => Likeness::Other,
            },
        }
    }
}

/// The server puts `user@host` together from what macOS says at that moment, and there the
/// network the Mac is on decides what follows the first dot.
fn mac_name(computer: &str) -> String {
    let (user, host) = computer.rsplit_once('@').unwrap_or(("", computer));
    let name = if host.parse::<std::net::IpAddr>().is_ok() { host } else { host.split('.').next().unwrap_or(host) };
    format!("{user}@{}", name.to_lowercase())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub reactions: bool,
    pub typing: bool,
    pub read_receipts: bool,
    pub edit: bool,
    pub unsend: bool,
    pub replies: bool,
    pub effects: bool,
    pub group_management: bool,
    pub mark_unread: bool,
    pub facetime: bool,
    pub scheduled_messages: bool,
    /// Reading a person's Focus, and breaking through it, both landed in Monterey.
    pub focus_status: bool,
}

/// Leading integer of `macosVersion`, 0 when unknown.
pub fn macos_major(info: Option<&ServerInfo>) -> u32 {
    let version = info.and_then(|info| info.macos_version.as_deref()).unwrap_or("0");
    let digits: String = version.trim_start().chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().unwrap_or(0)
}

pub fn capabilities_for(info: Option<&ServerInfo>) -> Capabilities {
    let private_api = info.is_some_and(|info| info.private_api && info.helper_connected);
    let major = macos_major(info);
    // On macOS 26 the helper calls an IMChat edit selector that no longer exists,
    // which crashes Messages.app and drops the helper for 30 s, and its FaceTime
    // helper does not inject at all (bluebubbles-server#776).
    let before_26 = major < 26;
    // On macOS 27 every Focus lookup fails in the helper with "Selector not found!",
    // and the failed calls queue behind each other until the server stops answering.
    let before_27 = major < 27;
    Capabilities {
        reactions: private_api,
        typing: private_api,
        read_receipts: private_api,
        edit: private_api && before_26,
        unsend: private_api,
        replies: private_api,
        effects: private_api,
        group_management: private_api,
        mark_unread: private_api,
        facetime: private_api && before_26,
        scheduled_messages: info.is_some(),
        focus_status: private_api && major >= 12 && before_27,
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

/// Between the names of people who share an address.
pub(crate) const EITHER: &str = " or ";

/// A contact's first name, or the whole address when the handle has no name. An
/// address several people share has the first name of each.
pub fn given_name(handle: &Handle) -> String {
    let first = |name: &str| name.split_whitespace().next().unwrap_or(name).to_owned();
    match handle.name.as_deref().map(str::trim) {
        Some(name) if !name.is_empty() => name.split(EITHER).map(first).collect::<Vec<_>>().join(EITHER),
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

    #[test]
    fn a_server_is_the_same_by_account_and_mac_and_never_by_address() {
        let server = |account: &str, computer: &str| {
            let known = |value: &str| (!value.is_empty()).then(|| value.to_owned());
            ServerIdentity { account: known(account), computer: known(computer) }
        };
        let mine = server("me", "me@mac.local");
        for (here, expected) in [
            (server("me", "me@mac.local"), Likeness::Same),
            (server("me", "me@Mac.office.lan"), Likeness::Same),
            (server("me", "me@studio.local"), Likeness::Other),
            (server("me", "you@mac.local"), Likeness::Other),
            (server("you", "me@mac.local"), Likeness::Other),
            (server("", "me@studio.local"), Likeness::Other),
            (server("", "me@mac.local"), Likeness::Silent),
            (server("me", ""), Likeness::Silent),
            (server("", ""), Likeness::Silent),
        ] {
            assert_eq!(mine.compare(&here), expected, "{here:?}");
        }
        assert_eq!(server("", "me@mac").compare(&server("", "me@mac")), Likeness::Same);
        assert_eq!(server("", "me@mac").compare(&mine), Likeness::Untold);
        assert_eq!(server("me", "").compare(&mine), Likeness::Untold);
        assert_eq!(server("me", "me@10.0.0.1").compare(&server("me", "me@10.0.0.2")), Likeness::Other);
    }

    fn info(macos: &str, private_api: bool, helper_connected: bool) -> ServerInfo {
        ServerInfo { version: "1.9.9".into(), macos_version: Some(macos.into()), private_api, helper_connected, ..ServerInfo::default() }
    }

    #[test]
    fn private_api_features_need_the_api_and_the_helper() {
        let off = capabilities_for(Some(&info("15.1", true, false)));
        assert!(!off.reactions && !off.typing && !off.read_receipts && !off.edit && !off.focus_status);
        assert!(off.scheduled_messages);
        let on = capabilities_for(Some(&info("15.1", true, true)));
        assert!(on.reactions && on.typing && on.read_receipts && on.edit && on.unsend && on.facetime && on.focus_status && on.mark_unread);
    }

    #[test]
    fn an_unnamed_group_is_titled_by_first_names() {
        let person = |name: Option<&str>, address: &str| Handle { address: address.into(), service: Service::default(), name: name.map(Into::into), avatar: None };
        let group = |people: Vec<Handle>| Chat { is_group: true, participants: people, ..Chat::default() };
        let (ana, ben) = (person(Some("Ana Ruiz"), "a@x"), person(Some("Ben Okafor"), "b@x"));
        let (cleo, dan) = (person(Some("Cleo"), "c@x"), person(None, "+14155550100"));
        assert_eq!(chat_title(&group(vec![ana.clone(), ben.clone()])), "Ana & Ben");
        assert_eq!(chat_title(&group(vec![ana.clone(), ben.clone(), cleo.clone(), dan.clone()])), "Ana, Ben, Cleo & +14155550100");
        assert_eq!(chat_title(&group(vec![ana.clone(), ben.clone(), cleo, dan, ana.clone()])), "Ana, Ben, Cleo & 2 more");
        let named = Chat { display_name: Some("Family".into()), ..group(vec![ana.clone(), ben]) };
        assert_eq!(chat_title(&named), "Family");
        assert_eq!(chat_title(&Chat { participants: vec![ana.clone()], ..Chat::default() }), "Ana Ruiz");
        let home = person(Some("Ana Ruiz or Ben Okafor"), "home@x");
        assert_eq!(chat_title(&group(vec![home, ana])), "Ana or Ben & Ana");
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
