//! chat.db keeps one chat per address, so a person texted on two numbers shows
//! up twice. Those fold into one conversation: the most recently active chat is
//! the primary the sidebar lists and sends go to; the others lend their messages.

use std::collections::HashMap;
use std::sync::Arc;

use crate::contacts::{AddressMap, ContactIndex, canonical, is_international};
use crate::findmy::normalize_address;
use crate::model::{Chat, FocusStatus, Handle, Message};
use crate::store::{AppState, Reach, is_unstarted};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Grouping {
    /// Member guid to primary guid, only for chats in a merged conversation.
    pub primary_of: HashMap<String, String>,
    /// Primary guid to every member guid, itself first.
    pub merged: HashMap<String, Vec<String>>,
}

/// Groups one-to-one chats by the contact that owns their address, else by the
/// address itself. A number without its country code joins the international one
/// it is the rest of only when there is one: sends go to the primary, so two
/// numbers that may be two people stay apart.
pub fn group_chats(chats: &[Arc<Chat>], contacts: &ContactIndex) -> Grouping {
    let people: Vec<(&Chat, &str, String)> = chats
        .iter()
        // Sends go to the primary, which has to be one that a server knows.
        .filter(|chat| !chat.is_group && chat.participants.len() == 1 && !is_unstarted(&chat.guid))
        .filter_map(|chat| {
            let address = chat.participants[0].address.as_str();
            Some((&**chat, address, canonical(address)?))
        })
        .collect();
    let mut unknown: AddressMap<&str> = AddressMap::default();
    for (_, address, number) in
        people.iter().filter(|(_, address, _)| contacts.owner(address).is_none() && is_international(address))
    {
        unknown.insert(address, number);
    }
    let mut by_key: HashMap<String, Vec<&Chat>> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for (chat, address, number) in &people {
        let chat = *chat;
        let key = match contacts.owner(address) {
            Some(contact) => contact.to_owned(),
            None => format!("address:{}", unknown.get(address).copied().unwrap_or(number)),
        };
        match by_key.get_mut(&key) {
            Some(list) => list.push(chat),
            None => {
                order.push(key.clone());
                by_key.insert(key, vec![chat]);
            }
        }
    }
    let mut grouping = Grouping::default();
    for key in order {
        let mut members = by_key.remove(&key).unwrap_or_default();
        if members.len() < 2 {
            continue;
        }
        members.sort_by_key(|member| std::cmp::Reverse(member.last_activity));
        let primary = members[0].guid.clone();
        for chat in &members {
            grouping.primary_of.insert(chat.guid.clone(), primary.clone());
        }
        grouping.merged.insert(primary, members.iter().map(|chat| chat.guid.clone()).collect());
    }
    grouping
}

pub fn conversation_guid<'a>(grouping: &'a Grouping, guid: &'a str) -> &'a str {
    grouping.primary_of.get(guid).map(String::as_str).unwrap_or(guid)
}

pub fn conversation_members(grouping: &Grouping, guid: &str) -> Vec<String> {
    match grouping.merged.get(conversation_guid(grouping, guid)) {
        Some(members) => members.clone(),
        None => vec![guid.to_owned()],
    }
}

/// A stable key for a conversation: the same whichever member is primary today.
pub fn conversation_key(grouping: &Grouping, guid: &str) -> String {
    conversation_members(grouping, guid).into_iter().min().unwrap_or_else(|| guid.to_owned())
}

/// The rows the sidebar shows: every chat not folded into another, in `state.chats` order.
pub fn conversation_chats(state: &AppState) -> Vec<Arc<Chat>> {
    state.chats.iter().filter(|chat| conversation_guid(&state.grouping, &chat.guid) == chat.guid).cloned().collect()
}

/// Every loaded message across the members, oldest first.
pub fn conversation_messages(state: &AppState, guid: &str) -> Vec<Arc<Message>> {
    let members = conversation_members(&state.grouping, guid);
    if members.len() == 1 {
        return state.messages.get(&members[0]).cloned().unwrap_or_default();
    }
    let mut all: Vec<Arc<Message>> =
        members.iter().filter_map(|member| state.messages.get(member)).flatten().cloned().collect();
    all.sort_by_key(|message| message.date);
    all
}

pub fn conversation_unread(state: &AppState, guid: &str) -> bool {
    let members = conversation_members(&state.grouping, guid);
    members.iter().any(|member| state.chat(member).is_some_and(|chat| chat.unread))
}

pub fn conversation_typing(state: &AppState, guid: &str) -> bool {
    conversation_members(&state.grouping, guid).iter().any(|member| state.typing.contains(member))
}

/// True while the server may have rows of any member that are not here.
pub fn conversation_has_older(state: &AppState, guid: &str) -> bool {
    conversation_members(&state.grouping, guid).iter().any(|member| state.reach.get(member) != Some(&Reach::Whole))
}

pub fn conversation_loading(state: &AppState, guid: &str) -> bool {
    conversation_members(&state.grouping, guid).iter().any(|member| state.loading.contains(member))
}

/// The addresses the conversation reaches the person on, primary first, deduplicated.
pub fn conversation_handles(state: &AppState, guid: &str) -> Vec<Handle> {
    let mut handles: Vec<Handle> = Vec::new();
    for member in conversation_members(&state.grouping, guid) {
        let Some(chat) = state.chat(&member) else { continue };
        for handle in &chat.participants {
            if !handles.iter().any(|item| item.address == handle.address) {
                handles.push(handle.clone());
            }
        }
    }
    handles
}

/// The key a Focus answer is kept under: one person, however many numbers they have.
pub fn focus_key(address: &str) -> String {
    normalize_address(address)
}

/// The Focus of the person on the other end. A group, or anyone not asked about, is Unknown.
pub fn conversation_focus(state: &AppState, guid: &str) -> FocusStatus {
    let Some(chat) = state.chat(conversation_guid(&state.grouping, guid)) else {
        return FocusStatus::Unknown;
    };
    if chat.is_group {
        return FocusStatus::Unknown;
    }
    let handles = conversation_handles(state, guid);
    let Some(first) = handles.first() else {
        return FocusStatus::Unknown;
    };
    state.focus.get(&focus_key(&first.address)).copied().unwrap_or(FocusStatus::Unknown)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Contact, Service};

    fn chat(guid: &str, address: &str, last_activity: i64) -> Arc<Chat> {
        Arc::new(Chat {
            guid: guid.into(),
            identifier: address.into(),
            participants: vec![Handle {
                address: address.into(),
                service: Service::IMessage,
                name: None,
                avatar: None,
            }],
            last_activity,
            ..Chat::default()
        })
    }

    #[test]
    fn folds_chats_that_share_a_contact_and_keeps_the_newest_primary() {
        let chats = vec![
            chat("phone", "+32470000001", 5000),
            chat("mail", "papa@example.com", 1000),
            chat("other", "+15550000", 10),
        ];
        let contacts = vec![Contact {
            id: "papa".into(),
            name: "Papa".into(),
            addresses: vec!["+32 470 00 00 01".into(), "papa@example.com".into()],
            avatar: None,
        }];
        let grouping = group_chats(&chats, &ContactIndex::new(&contacts));
        assert_eq!(grouping.merged.get("phone"), Some(&vec!["phone".to_owned(), "mail".to_owned()]));
        assert_eq!(conversation_guid(&grouping, "mail"), "phone");
        assert_eq!(conversation_guid(&grouping, "other"), "other");
        assert_eq!(conversation_members(&grouping, "other"), vec!["other".to_owned()]);
        assert_eq!(conversation_key(&grouping, "phone"), "mail");
    }

    #[test]
    fn an_address_on_two_cards_of_one_name_joins_neither_whatever_their_order() {
        let chats =
            vec![chat("home", "+34922000001", 30), chat("father", "+34600000001", 20), chat("son", "+34600000002", 10)];
        let card = |id: &str, own: &str| Contact {
            id: id.into(),
            name: "Juan Perez".into(),
            addresses: vec![own.into(), "+34922000001".into()],
            avatar: None,
        };
        let cards = [card("1", "+34600000001"), card("2", "+34600000002")];
        for order in [cards.clone(), [cards[1].clone(), cards[0].clone()]] {
            let contacts = ContactIndex::new(&order);
            assert!(group_chats(&chats, &contacts).merged.is_empty());
            assert_eq!(contacts.resolve("+34922000001"), Some("Juan Perez"));
        }
    }

    #[test]
    fn folds_the_same_address_without_a_contact_and_keeps_sender_ids_apart() {
        let chats = vec![
            chat("sms", "+15550101", 10),
            chat("imsg", "+1 555 0101", 20),
            chat("wise", "Wise", 5),
            chat("wise2", "Wise", 4),
            chat("info", "Info2", 3),
            chat("promo", "Promo2", 2),
        ];
        let grouping = group_chats(&chats, &ContactIndex::default());
        assert_eq!(conversation_guid(&grouping, "sms"), "imsg");
        assert_eq!(conversation_guid(&grouping, "wise2"), "wise");
        assert_eq!(conversation_guid(&grouping, "promo"), "promo");
    }

    #[test]
    fn keeps_two_strangers_apart_whose_numbers_only_end_the_same() {
        let chats = vec![chat("ny", "+12125550100", 10), chat("chicago", "+13125550100", 20)];
        assert!(group_chats(&chats, &ContactIndex::default()).merged.is_empty());
    }

    #[test]
    fn a_number_without_its_country_joins_the_only_one_it_can_be() {
        let (bare, spain, france) =
            (chat("bare", "612345678", 30), chat("es", "+34612345678", 20), chat("fr", "+33612345678", 10));
        let strangers = |chats: &[Arc<Chat>]| group_chats(chats, &ContactIndex::default());
        for chats in [[bare.clone(), spain.clone()], [spain.clone(), bare.clone()]] {
            assert_eq!(conversation_guid(&strangers(&chats), "es"), "bare");
        }
        assert!(strangers(&[bare.clone(), spain.clone(), france.clone()]).merged.is_empty());
        assert!(strangers(&[france.clone(), bare, spain.clone()]).merged.is_empty());

        // The card says Marta, not which of the two is hers.
        let card = Contact {
            id: "1".into(),
            name: "Marta".into(),
            addresses: vec!["612 34 56 78".into(), "marta@example.com".into()],
            avatar: None,
        };
        let contacts = ContactIndex::new(&[card]);
        let mail = chat("mail", "marta@example.com", 5);
        assert_eq!(conversation_guid(&group_chats(&[spain.clone(), mail.clone()], &contacts), "mail"), "es");
        let chats = [spain, france, mail];
        let contacts = contacts.with_contested(contacts.contest(chats.iter().map(|chat| &**chat)));
        assert!(group_chats(&chats, &contacts).merged.is_empty());
    }

    #[test]
    fn focus_key_is_one_per_person_or_sender() {
        assert_eq!(focus_key("Wise"), "wise");
        assert_eq!(focus_key("+34 600 111 222"), "600111222");
    }
}
