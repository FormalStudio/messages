//! Petrel's types to the model.

use std::collections::HashMap;
use std::path::PathBuf;

use petrel_proto as proto;
use proto::{Feature, Part, ReactionKind};

use crate::attachments::{DownloadPlan, download_plan};
use crate::bluebubbles::map::{clean_text, is_plain, merge_runs, text_effect};
use crate::contacts::ContactIndex;
use crate::findmy::FriendLocation;
use crate::model::{
    Attachment, Capabilities, Chat, Contact, FeatureOff, GroupEvent, Handle, Message, MessagePart, Reaction, RichRun,
    ScheduledMessage, ServerFeatures, ServerInfo, Service, Tapback, TapbackKind, UNKNOWN_MIME, UrlPreview,
};

const LINK_BALLOON: &str = "com.apple.messages.URLBalloonProvider";

fn to_service(service: proto::Service) -> Service {
    match service {
        proto::Service::IMessage => Service::IMessage,
        proto::Service::Sms => Service::Sms,
        proto::Service::Rcs => Service::Rcs,
    }
}

fn to_handle(address: &str, service: proto::Service, contacts: &ContactIndex) -> Handle {
    Handle {
        address: address.to_owned(),
        service: to_service(service),
        name: contacts.resolve(address).map(str::to_owned),
        avatar: contacts.avatar(address).map(str::to_owned),
    }
}

fn to_kind(kind: ReactionKind) -> Option<TapbackKind> {
    Some(match kind {
        ReactionKind::Love => TapbackKind::Love,
        ReactionKind::Like => TapbackKind::Like,
        ReactionKind::Dislike => TapbackKind::Dislike,
        ReactionKind::Laugh => TapbackKind::Laugh,
        ReactionKind::Emphasize => TapbackKind::Emphasize,
        ReactionKind::Question => TapbackKind::Question,
        ReactionKind::Emoji => TapbackKind::Emoji,
        // A message of its own, with `sticker_on`.
        ReactionKind::Sticker => return None,
    })
}

pub fn from_kind(kind: TapbackKind) -> ReactionKind {
    match kind {
        TapbackKind::Love => ReactionKind::Love,
        TapbackKind::Like => ReactionKind::Like,
        TapbackKind::Dislike => ReactionKind::Dislike,
        TapbackKind::Laugh => ReactionKind::Laugh,
        TapbackKind::Emphasize => ReactionKind::Emphasize,
        TapbackKind::Question => ReactionKind::Question,
        TapbackKind::Emoji => ReactionKind::Emoji,
    }
}

/// How each file of `message` is asked for.
pub(super) fn downloads(message: &proto::Message) -> impl Iterator<Item = (String, DownloadPlan)> {
    message
        .attachments()
        .filter(|file| file.ready)
        .map(|file| (file.guid.clone(), download_plan(Some(&file.name), Some(&file.mime), file.sticker)))
}

fn to_attachment(file: &proto::Attachment, local_path: Option<PathBuf>) -> Attachment {
    Attachment {
        guid: file.guid.clone(),
        name: file.name.clone(),
        mime: if file.mime.is_empty() { UNKNOWN_MIME.to_owned() } else { file.mime.clone() },
        bytes: file.bytes,
        width: file.width,
        height: file.height,
        measured: false,
        is_sticker: file.sticker,
        local_path,
        hidden: false,
        duration_ms: None,
    }
}

fn to_run(run: &proto::Run) -> RichRun {
    RichRun {
        text: run.text.replace('\u{fffc}', ""),
        bold: run.bold,
        italic: run.italic,
        underline: run.underline,
        strike: run.strike,
        link: run.link.clone(),
        mention: run.mention.clone(),
        effect: run.effect.and_then(|code| text_effect(code as f64)),
    }
}

/// None for a body that says nothing `text` does not already say.
fn to_parts(parts: &[Part]) -> Option<Vec<MessagePart>> {
    let shown: Vec<MessagePart> = parts
        .iter()
        .filter_map(|part| match part {
            Part::Text { runs, .. } => Some(merge_runs(runs.iter().map(to_run).collect()))
                .filter(|runs| !runs.is_empty())
                .map(|runs| MessagePart::Text { runs }),
            Part::Attachment { index, attachment } => {
                attachment.ready.then(|| MessagePart::Attachment { guid: attachment.guid.clone(), part: *index })
            }
            Part::Unsent { .. } => None,
        })
        .collect();
    match shown.as_slice() {
        [] => None,
        [MessagePart::Text { runs }] if runs.iter().all(is_plain) => None,
        _ => Some(shown),
    }
}

fn to_group_event(event: &proto::GroupEvent, service: proto::Service, contacts: &ContactIndex) -> GroupEvent {
    let person = |who: &Option<String>| who.as_deref().map(|address| to_handle(address, service, contacts));
    match event {
        proto::GroupEvent::Renamed { name } => GroupEvent::Rename { title: name.clone().unwrap_or_default() },
        proto::GroupEvent::Added { who } => GroupEvent::Join { who: person(who) },
        proto::GroupEvent::Removed { who } => GroupEvent::Remove { who: person(who) },
        proto::GroupEvent::Left => GroupEvent::Leave,
        proto::GroupEvent::PhotoChanged | proto::GroupEvent::PhotoRemoved => GroupEvent::Photo,
        proto::GroupEvent::Other => GroupEvent::Other,
    }
}

pub fn to_message(raw: &proto::Message, contacts: &ContactIndex, paths: &HashMap<String, PathBuf>) -> Message {
    let person = |address: &String| to_handle(address, raw.service, contacts);
    let mut text = clean_text(&raw.text());
    if let Some(shown) = raw.app.as_ref().and_then(|app| app.text.as_deref()).filter(|_| text.is_empty()) {
        text = clean_text(shown);
    }
    let gone = |part: &Part| matches!(part, Part::Unsent { .. });
    let all_gone = !raw.parts.is_empty() && raw.parts.iter().all(gone);
    let tapbacks = raw.reactions.iter().filter_map(|reaction| {
        Some(Tapback {
            guid: reaction.guid.clone(),
            kind: to_kind(reaction.kind)?,
            emoji: reaction.emoji.clone(),
            from_me: reaction.from_me,
            sender: reaction.from.as_ref().map(person),
            part: reaction.part,
        })
    });
    Message {
        guid: raw.guid.clone(),
        temp_guid: None,
        chat_guid: raw.chat.clone(),
        text,
        subject: raw.subject.as_deref().map(clean_text).filter(|subject| !subject.is_empty()),
        from_me: raw.from_me,
        sender: raw.from.as_ref().map(person),
        date: raw.date,
        date_delivered: raw.delivered_at,
        date_read: raw.read_at,
        date_edited: raw.edited_at,
        // With a part left, there is still a message.
        date_retracted: all_gone.then(|| raw.unsent_at.or(raw.edited_at).unwrap_or(raw.date)),
        delivered_quietly: raw.delivered_quietly.then_some(true),
        notified: raw.notified.then_some(true),
        service: to_service(raw.service),
        attachments: raw
            .attachments()
            .filter(|file| file.ready)
            .map(|file| to_attachment(file, paths.get(&file.guid).cloned()))
            .collect(),
        attachment_pending: raw.attachments().any(|file| !file.ready),
        tapbacks: tapbacks.collect(),
        parts: to_parts(&raw.parts),
        reply_to: raw.reply_to.as_ref().map(|target| target.message.clone()),
        sticker_for: raw.sticker_on.as_ref().map(|target| target.message.clone()),
        effect: raw.effect.clone(),
        error: raw.error.filter(|code| *code != 0).map(|code| format!("Not delivered (error {code})")),
        unconfirmed: false,
        is_audio: raw.audio,
        group_event: raw.event.as_ref().map(|event| to_group_event(event, raw.service, contacts)),
        reaction: None,
        balloon_bundle_id: raw
            .link
            .as_ref()
            .map(|_| LINK_BALLOON.to_owned())
            .or_else(|| raw.app.as_ref().map(|app| app.bundle.clone())),
        url_preview: raw.link.as_ref().map(|link| UrlPreview {
            url: link.url.clone(),
            title: link.title.clone(),
            summary: link.summary.clone(),
            image_path: None,
            image_attachment_guid: link.image.clone(),
            site_name: link.site.clone(),
        }),
    }
}

/// The reaction as the message it is in the Mac's table, for the news of it. None for a sticker.
pub fn to_reaction(raw: &proto::Reaction, on: &proto::Message, contacts: &ContactIndex) -> Option<Message> {
    Some(Message {
        guid: raw.guid.clone(),
        chat_guid: on.chat.clone(),
        from_me: raw.from_me,
        sender: raw.from.as_ref().map(|address| to_handle(address, on.service, contacts)),
        date: raw.date,
        service: to_service(on.service),
        reaction: Some(Reaction {
            target_guid: on.guid.clone(),
            kind: to_kind(raw.kind)?,
            emoji: raw.emoji.clone(),
            removed: false,
            part: raw.part,
        }),
        ..Message::default()
    })
}

pub fn to_chat(
    raw: &proto::Chat,
    icon: Option<String>,
    contacts: &ContactIndex,
    paths: &HashMap<String, PathBuf>,
) -> Chat {
    let last_message = raw.last_message.as_ref().map(|message| to_message(message, contacts, paths));
    Chat {
        guid: raw.guid.clone(),
        identifier: raw.identifier.clone(),
        group_id: raw.group_id.clone(),
        service: to_service(raw.service),
        is_group: raw.is_group,
        display_name: raw.name.clone().filter(|name| !name.is_empty()),
        icon,
        participants: raw.members.iter().map(|address| to_handle(address, raw.service, contacts)).collect(),
        pinned: raw.pinned,
        muted: raw.muted,
        read_receipts: None,
        archived: raw.archived,
        unread: raw.unread > 0,
        last_activity: last_message.as_ref().map_or(0, |message| message.date),
        last_message,
    }
}

pub fn to_contact(raw: &proto::Contact, avatar: Option<String>) -> Contact {
    Contact { id: raw.id.clone(), name: raw.name.clone(), addresses: raw.addresses.clone(), avatar }
}

pub fn to_scheduled(raw: proto::Scheduled) -> ScheduledMessage {
    ScheduledMessage { id: raw.id, chat_guid: raw.chat, text: raw.text, send_at: raw.at }
}

/// None before the Mac has read Find My for the first time. Who has no point on the map is left out.
pub fn to_friends(raw: &proto::Locations) -> Option<Vec<FriendLocation>> {
    let read_at = raw.read_at?;
    let friend = |raw: &proto::Located| {
        let point = raw.point?;
        Some(FriendLocation {
            id: raw.id.clone(),
            name: Some(raw.name.clone()),
            addresses: raw.addresses.clone(),
            latitude: point.latitude,
            longitude: point.longitude,
            accuracy: Some(point.accuracy),
            timestamp: raw.at.unwrap_or(read_at),
            label: raw.place.clone(),
            is_sharing: true,
        })
    };
    Some(raw.people.iter().filter_map(friend).collect())
}

/// What the settings call a feature that is off.
fn feature_name(feature: Feature) -> Option<&'static str> {
    Some(match feature {
        Feature::SendText => "Sending messages",
        Feature::SendFile => "Sending files",
        Feature::NewChat => "New conversations",
        Feature::Schedule => "Send later",
        Feature::React => "Reactions",
        Feature::ReactEmoji => "Emoji reactions",
        Feature::Reply => "Replies",
        Feature::Edit => "Editing",
        Feature::Unsend => "Undo send",
        Feature::MarkRead => "Read receipts",
        Feature::MarkUnread => "Mark as unread",
        Feature::Typing => "Typing indicator",
        Feature::Notify => "Notify Anyway",
        Feature::GroupName => "Group names",
        Feature::GroupMembers => "Group members",
        Feature::LeaveGroup => "Leaving groups",
        Feature::DeleteChat => "Deleting conversations",
        Feature::FindMy => "Find My locations",
        Feature::Unknown => return None,
    })
}

pub fn to_server_info(raw: &proto::Info) -> ServerInfo {
    ServerInfo {
        version: raw.version.clone(),
        macos_version: Some(raw.macos.clone()),
        icloud_account: raw.account.clone(),
        features: Some(to_features(&raw.features)),
        ..ServerInfo::default()
    }
}

pub fn to_features(raw: &[proto::FeatureState]) -> ServerFeatures {
    let can = |feature| raw.iter().any(|state| state.feature == feature && state.available);
    let off = raw.iter().filter(|state| !state.available);
    ServerFeatures {
        can: Capabilities {
            send_text: can(Feature::SendText),
            send_files: can(Feature::SendFile),
            new_chat: can(Feature::NewChat),
            reactions: can(Feature::React),
            emoji_reactions: can(Feature::ReactEmoji),
            typing: can(Feature::Typing),
            read_receipts: can(Feature::MarkRead),
            edit: can(Feature::Edit),
            unsend: can(Feature::Unsend),
            replies: can(Feature::Reply),
            rename_group: can(Feature::GroupName),
            group_members: can(Feature::GroupMembers),
            leave_group: can(Feature::LeaveGroup),
            delete_chat: can(Feature::DeleteChat),
            mark_unread: can(Feature::MarkUnread),
            scheduled_messages: can(Feature::Schedule),
            notify_anyway: can(Feature::Notify),
            find_my: can(Feature::FindMy),
            // No request of Petrel's does these.
            effects: false,
            facetime: false,
            focus_status: false,
        },
        off: off
            .filter_map(|state| {
                Some(FeatureOff {
                    name: feature_name(state.feature)?.to_owned(),
                    reason: state.reason.clone().unwrap_or_default(),
                })
            })
            .collect(),
    }
}
